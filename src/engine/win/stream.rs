//! Emisión desde Windows: toma los frames que dibuja el motor, los codifica en
//! H.264 y los reparte a los destinos con la misma salida RTMP que usa macOS.
//!
//! Por ahora sólo lleva vídeo (el audio llega con la captura de WASAPI).

use super::audio::{AudioSinkFn, Mixer};
use super::flv::{self, StreamInfo};
use super::h264::H264Encoder;
use super::keyframe::{KeyframeNeed, KeyframeRequester};
use super::output::{BroadcastOptions, Broadcaster, DestState, Headers, OutputWorkers};
use crate::config::Destination;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct StreamParams {
    /// Deben ser pares.
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub destinations: Vec<Destination>,
    pub auto_reconnect: bool,
}

/// Dibuja el lienzo y lo devuelve como BGRA de `width` × `height`.
pub type RenderFrame = Box<dyn FnMut(u32, u32) -> Vec<u8> + Send>;

/// Estado de un destino para la interfaz.
pub struct DestSnapshot {
    pub id: u64,
    pub state: DestState,
    pub kbps: u32,
    pub dropped_frames: u64,
    pub total_frames: u64,
}

pub struct Stream {
    mixer: Arc<Mixer>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    broadcaster: Arc<Mutex<Option<Broadcaster>>>,
    want_keyframe: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    started: Instant,
}

impl Stream {
    pub fn start(
        params: StreamParams,
        mut render: RenderFrame,
        workers: OutputWorkers,
        mixer: Arc<Mixer>,
    ) -> Result<Self, String> {
        let mut encoder = H264Encoder::new(params.width, params.height, params.fps, params.video_kbps)?;
        // Un primer frame negro para conocer SPS y PPS: las cabeceras tienen que estar antes de conectar.
        let black = [0u8, 0, 0, 255].repeat((params.width * params.height) as usize);
        encoder.encode(&black)?;
        let avc_config = encoder.avc_config().ok_or("el codificador no entregó SPS/PPS")?;
        encoder.force_keyframe();

        let info = StreamInfo {
            width: params.width,
            height: params.height,
            fps: params.fps,
            video_kbps: params.video_kbps,
            audio_kbps: params.audio_kbps,
            hevc: false,
        };
        let headers = Headers {
            metadata: Some(flv::metadata_packet(&info)),
            video: vec![flv::video_sequence_header_track(&avc_config, false, 0)],
            audio: None,
        };
        let want_keyframe = Arc::new(AtomicBool::new(true));
        let request: KeyframeRequester = {
            let flag = want_keyframe.clone();
            Arc::new(move |_track, _need: KeyframeNeed| flag.store(true, Ordering::Release))
        };
        let options = BroadcastOptions {
            hevc: false,
            auto_reconnect: params.auto_reconnect,
            max_reconnect_attempts: None,
            video_tracks: 1,
        };
        let broadcaster = Broadcaster::start(workers, &params.destinations, options, headers, request);
        let broadcaster = Arc::new(Mutex::new(Some(broadcaster)));

        // El audio empieza con el destino ya creado, para que su cabecera no se pierda.
        // El reloj del audio es también el del vídeo: así no se desfasan.
        let audio_target = broadcaster.clone();
        let sink: AudioSinkFn = Box::new(move |packet| {
            if let Some(broadcaster) = audio_target.lock().as_ref() {
                broadcaster.push(&packet);
            }
        });
        let started = match mixer.start_encoding(params.audio_kbps, sink) {
            Ok(started) => started,
            Err(e) => {
                log::warn!("la emisión sigue sin audio: {e:#}");
                Instant::now()
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let pump = Pump {
            encoder,
            render: std::mem::replace(&mut render, Box::new(|_, _| Vec::new())),
            broadcaster: broadcaster.clone(),
            stop: stop.clone(),
            want_keyframe: want_keyframe.clone(),
            frames: frames.clone(),
            width: params.width,
            height: params.height,
            fps: params.fps.clamp(1, 120),
            started,
        };
        let thread = std::thread::Builder::new()
            .name("midulive-video".to_string())
            .spawn(move || pump.run())
            .map_err(|e| format!("no se pudo crear el hilo de vídeo: {e}"))?;
        Ok(Self { mixer, stop, thread: Some(thread), broadcaster, want_keyframe, frames, started })
    }

    pub fn secs(&self) -> u64 {
        self.started.elapsed().as_secs()
    }

    pub fn frames_encoded(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    pub fn destinations(&self) -> Vec<DestSnapshot> {
        let guard = self.broadcaster.lock();
        let Some(broadcaster) = guard.as_ref() else { return Vec::new() };
        broadcaster
            .statuses()
            .iter()
            .map(|status| DestSnapshot {
                id: status.id,
                state: status.state(),
                kbps: status.kbps.load(Ordering::Relaxed),
                dropped_frames: status.dropped_frames.load(Ordering::Relaxed),
                total_frames: status.total_frames.load(Ordering::Relaxed),
            })
            .collect()
    }

    pub fn add(&self, dest: &Destination) {
        if let Some(broadcaster) = self.broadcaster.lock().as_mut() {
            broadcaster.add(dest);
        }
        self.want_keyframe.store(true, Ordering::Release);
    }

    pub fn remove(&self, id: u64) {
        if let Some(broadcaster) = self.broadcaster.lock().as_mut() {
            broadcaster.remove(id);
        }
    }

    /// Fuerza un keyframe (por ejemplo tras reconectar un destino).
    pub fn resync(&self) {
        self.want_keyframe.store(true, Ordering::Release);
    }

    pub fn stop(mut self) {
        self.mixer.stop_encoding();
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some(broadcaster) = self.broadcaster.lock().take() {
            broadcaster.stop();
        }
    }
}

struct Pump {
    encoder: H264Encoder,
    render: RenderFrame,
    broadcaster: Arc<Mutex<Option<Broadcaster>>>,
    stop: Arc<AtomicBool>,
    want_keyframe: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    width: u32,
    height: u32,
    fps: u32,
    started: Instant,
}

impl Pump {
    fn run(mut self) {
        let period = Duration::from_micros(1_000_000 / u64::from(self.fps));
        let mut next = Instant::now();
        while !self.stop.load(Ordering::Acquire) {
            if self.want_keyframe.swap(false, Ordering::AcqRel) {
                self.encoder.force_keyframe();
            }
            let bgra = (self.render)(self.width, self.height);
            match self.encoder.encode(&bgra) {
                Ok(Some(frame)) => {
                    let ts_ms = self.started.elapsed().as_millis() as u32;
                    let packet = flv::video_frame_track(frame.avcc.len(), frame.keyframe, ts_ms, 0, false, 0, |body| {
                        body.extend_from_slice(&frame.avcc);
                        true
                    });
                    if let Some(packet) = packet {
                        if let Some(broadcaster) = self.broadcaster.lock().as_ref() {
                            broadcaster.push(&packet);
                        }
                        self.frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(None) => {}
                Err(e) => log::warn!("error al codificar un frame: {e}"),
            }
            next += period;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else if now - next > period * 5 {
                // Se ha ido muy por detrás: se reanuda desde ahora en lugar de intentar recuperar.
                next = now;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Platform;
    use crate::engine::flv::Amf;
    use crate::engine::rtmp::{ChunkReader, Message, write_chunks};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;

    /// Servidor RTMP mínimo: acepta una publicación y reenvía lo que recibe.
    fn fake_server() -> (u16, mpsc::Receiver<Message>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut c0c1 = [0u8; 1537];
            let mut sock = loop {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                if sock.read_exact(&mut c0c1[..1]).is_ok() && c0c1[0] == 3 {
                    break sock;
                }
            };
            sock.read_exact(&mut c0c1[1..]).unwrap();
            let mut s = vec![3u8];
            s.extend_from_slice(&[0u8; 1536]);
            s.extend_from_slice(&c0c1[1..]);
            sock.write_all(&s).unwrap();
            let mut c2 = [0u8; 1536];
            sock.read_exact(&mut c2).unwrap();
            let mut reader = ChunkReader::default();
            let mut buf = [0u8; 64 * 1024];
            let reply = |sock: &mut std::net::TcpStream, values: &[Amf]| {
                let mut body = Vec::new();
                values.iter().for_each(|v| v.encode(&mut body));
                let mut out = Vec::new();
                write_chunks(&mut out, 3, 20, 0, 0, &body, 128);
                sock.write_all(&out).unwrap();
            };
            loop {
                let n = match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                for msg in reader.feed(&buf[..n]).unwrap() {
                    if msg.type_id == 20 {
                        let cmd = crate::engine::flv::amf_decode_all(&msg.payload);
                        let name = cmd.first().and_then(Amf::as_str).unwrap_or_default().to_string();
                        let txn = cmd.get(1).and_then(Amf::as_f64).unwrap_or(0.0);
                        match name.as_str() {
                            "connect" => reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Null]),
                            "createStream" => {
                                reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Number(1.0)])
                            }
                            "publish" => reply(
                                &mut sock,
                                &[
                                    Amf::str("onStatus"),
                                    Amf::Number(0.0),
                                    Amf::Null,
                                    Amf::Object(vec![
                                        ("level".into(), Amf::str("status")),
                                        ("code".into(), Amf::str("NetStream.Publish.Start")),
                                    ]),
                                ],
                            ),
                            _ => {}
                        }
                    } else if matches!(msg.type_id, 8 | 9 | 18) && tx.send(msg).is_err() {
                        return;
                    }
                }
            }
        });
        (port, rx)
    }

    #[test]
    fn a_stream_reaches_the_server_with_headers_a_keyframe_and_frames() {
        let (port, received) = fake_server();
        let mut dest = Destination::new(Platform::Custom);
        dest.server = format!("rtmp://127.0.0.1:{port}/live");
        dest.key = "local".into();
        let params = StreamParams {
            width: 320,
            height: 180,
            fps: 30,
            video_kbps: 1500,
            audio_kbps: 160,
            destinations: vec![dest],
            auto_reconnect: false,
        };
        // Un degradado que se mueve, para que los frames inter no salgan vacíos.
        let mut tick = 0u8;
        let render: RenderFrame = Box::new(move |w, h| {
            tick = tick.wrapping_add(7);
            (0..w * h).flat_map(|i| [(i % w) as u8, tick, (i / w) as u8, 255]).collect()
        });
        let workers = OutputWorkers::default();
        let mixer = Mixer::start();
        let stream = Stream::start(params, render, workers.clone(), mixer.clone()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(8);
        let (mut metadata, mut seq_header, mut keyframes, mut inter) = (0, 0, 0, 0);
        let (mut audio_header, mut audio_frames) = (0, 0);
        while Instant::now() < deadline && (inter < 10 || audio_frames < 5) {
            let Ok(msg) = received.recv_timeout(Duration::from_millis(500)) else { continue };
            match msg.type_id {
                18 => metadata += 1,
                8 => {
                    assert_eq!(msg.payload[0] >> 4, 10, "códec AAC");
                    match msg.payload[1] {
                        0 => audio_header += 1,
                        _ => audio_frames += 1,
                    }
                }
                9 => {
                    let (frame_type, avc_type) = (msg.payload[0] >> 4, msg.payload[1]);
                    assert_eq!(msg.payload[0] & 0x0F, 7, "códec AVC");
                    match (frame_type, avc_type) {
                        (1, 0) => seq_header += 1,
                        (1, 1) => keyframes += 1,
                        (2, 1) => inter += 1,
                        other => panic!("paquete de vídeo inesperado: {other:?}"),
                    }
                }
                _ => {}
            }
        }
        assert!(stream.frames_encoded() > 0);
        assert!(stream.destinations().iter().all(|d| d.state == DestState::Live), "el destino está en directo");
        stream.stop();
        mixer.shutdown();
        workers.wait();
        assert_eq!(metadata, 1, "metadatos una vez");
        assert_eq!(audio_header, 1, "cabecera de audio una vez");
        assert!(audio_frames >= 5, "paquetes de audio: {audio_frames}");
        assert_eq!(seq_header, 1, "cabecera de secuencia AVC una vez");
        assert!(keyframes >= 1, "al menos un keyframe");
        assert!(inter >= 10, "frames inter: {inter}");
    }
}
