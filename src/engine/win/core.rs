//! Motor de Windows (hito 1): la interfaz funciona entera, pero todavía no hay
//! captura, composición ni codificador de vídeo, así que no se puede emitir.
//!
//! Expone la misma API que el motor de macOS (`engine::core`). Cada pieza que
//! falta se sustituye aquí por la real en los hitos siguientes: captura de
//! pantalla, codificador NVENC y salida RTMP, y después audio y cámara.

use super::audio::Mixer;
use super::audio_in::{Capture, Source};
use super::capture::{DisplayCapture, Notify, Slot};
use super::compositor::Compositor;
use super::devices;
use super::enhanced::EnhancedState;
use super::gpu::{EncoderStatus, GpuStats};
use super::output::{DestState, OutputWorkers};
use super::stream::{RenderFrame, Stream, StreamParams};
use super::sys::PixelBuffer;
use crate::config::{
    AudioSettings, Canvas, ChatHighlight, ChatMessage, Config, Crop, Destination, Rect, Scene, SourceKind,
    TransitionSettings, TwitchAlert, VideoSettings,
};
use crate::i18n::tr;
use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct DestStats {
    pub id: u64,
    pub state: Option<DestState>,
    pub kbps: u32,
    pub dropped_frames: u64,
    /// Fotogramas de vídeo que llegaron a este destino (enviados + descartados).
    pub total_frames: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Levels {
    pub mic: (f32, f32),
    pub system: (f32, f32),
    pub master: (f32, f32),
    pub mic_live: bool,
    pub system_live: bool,
    /// El micrófono llega recortado del dispositivo.
    pub mic_clipping: bool,
}

/// Bitrate de vídeo de un lienzo en marcha: el configurado y el que usa ahora.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasBitrate {
    pub canvas: Canvas,
    pub current: u32,
    pub target: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub render_fps: f32,
    pub streaming: bool,
    pub recording: bool,
    pub stream_secs: u64,
    pub record_secs: u64,
    pub frames_encoded: u64,
    pub frames_lagged: u64,
    /// Frames que el codificador no pudo procesar.
    pub frames_failed: u64,
    pub total_kbps: u32,
    pub dests: Vec<DestStats>,
    pub bitrates: Vec<CanvasBitrate>,
    pub record_bytes: u64,
    pub record_error: Option<String>,
    pub cpu_percent: f32,
    pub mem_mb: f32,
    pub gpu: GpuStats,
    /// Codificadores activos (uno por lienzo que emite o graba).
    pub encoders: Vec<EncoderStatus>,
    /// Twitch Enhanced Broadcasting en la emisión en curso.
    pub enhanced: Option<EnhancedState>,
}

/// Estado de la imagen de una fuente antes de emitir.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameHealth {
    /// Todavía no ha llegado ningún frame (permiso denegado, dispositivo ocupado…).
    Missing,
    /// La imagen es negra.
    Black,
    Ok,
}

fn not_yet() -> anyhow::Error {
    anyhow::anyhow!(
        "{}",
        tr(
            "Emitir y grabar todavía no están disponibles en Windows",
            "Streaming and recording aren't available on Windows yet"
        )
    )
}

/// Lado máximo de la imagen de vista previa (la ventana no pide más).
const MAX_PREVIEW_SIDE: u32 = 2560;

struct Inner {
    scene: Mutex<Arc<Scene>>,
    chat_messages: Mutex<Arc<Vec<ChatMessage>>>,
    mixer: Arc<Mixer>,
    in_transition: AtomicBool,
    preview_seen_ns: AtomicU64,
    /// Avisa a la UI de que hay una vista previa nueva.
    preview_tx: async_channel::Sender<()>,
    video: Mutex<(u32, u32)>,
    vertical: Mutex<Option<(u32, u32)>>,
    preview_canvases: Mutex<Vec<Canvas>>,
    preview_sizes: Mutex<HashMap<Canvas, (u32, u32)>>,
    frames: Mutex<HashMap<Canvas, PixelBuffer>>,
    /// Imágenes sustituidas que la UI debe sacar del atlas de GPUI.
    retired: Mutex<Vec<Arc<gpui_kit::RenderImage>>>,
    compositor: Mutex<Compositor>,
    /// Sube con cada cambio que obliga a volver a dibujar (también al llegar un frame capturado).
    generation: Arc<AtomicU64>,
    stop: AtomicBool,
    /// Capturas de pantalla en marcha, una por (pantalla, cursor).
    captures: Mutex<HashMap<(u32, bool), DisplayCapture>>,
    /// Dónde llegan los frames de cada fuente de pantalla de la escena.
    source_slots: Mutex<HashMap<u64, Slot>>,
    /// Una sola sincronización de capturas a la vez.
    sync_lock: Mutex<()>,
    capture_fps: AtomicU32,
    stream: Mutex<Option<Stream>>,
    workers: OutputWorkers,
    audio_sessions: Mutex<AudioSessions>,
}

/// Capturas de audio abiertas: el micrófono (con el dispositivo pedido) y el sonido del sistema.
#[derive(Default)]
struct AudioSessions {
    mic: Option<(Option<String>, Capture)>,
    system: Option<Capture>,
}

impl Inner {
    fn touch(&self) {
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// Pone en marcha las capturas que necesita la escena actual y detiene las demás.
    fn sync_captures(&self) {
        let _one_at_a_time = self.sync_lock.lock();
        let scene = self.scene.lock().clone();
        let fps = self.capture_fps.load(Ordering::Relaxed);
        let wanted: Vec<(u64, (u32, bool))> = scene
            .sources
            .iter()
            .filter_map(|source| match &source.kind {
                SourceKind::Display { display_id, show_cursor, uuid } => {
                    Some((source.id, (devices::resolve_display(*display_id, uuid.as_deref()), *show_cursor)))
                }
                _ => None,
            })
            .collect();
        let keep: HashSet<(u32, bool)> = wanted.iter().map(|(_, key)| *key).collect();
        let mut captures = self.captures.lock();
        let stale: Vec<(u32, bool)> = captures.keys().filter(|key| !keep.contains(key)).copied().collect();
        let stopped: Vec<DisplayCapture> = stale.iter().filter_map(|key| captures.remove(key)).collect();
        for &(_, key) in &wanted {
            if captures.contains_key(&key) {
                continue;
            }
            let generation = self.generation.clone();
            let notify: Notify = Arc::new(move || {
                generation.fetch_add(1, Ordering::Release);
            });
            match DisplayCapture::start(key.0, key.1, fps, notify) {
                Ok(capture) => {
                    captures.insert(key, capture);
                }
                Err(e) => log::warn!("no se pudo capturar la pantalla {}: {e}", key.0),
            }
        }
        let slots: HashMap<u64, Slot> =
            wanted.iter().filter_map(|(id, key)| Some((*id, captures.get(key)?.slot()))).collect();
        *self.source_slots.lock() = slots;
        drop(captures);
        // Al soltarlas se detienen las capturas que ya no se ven.
        drop(stopped);
        self.touch();
    }

    fn canvas_size(&self, canvas: Canvas) -> (u32, u32) {
        match canvas {
            Canvas::Main => *self.video.lock(),
            Canvas::Vertical => self.vertical.lock().unwrap_or((1080, 1920)),
        }
    }

    /// Dibuja la escena en cada lienzo de la vista previa y publica el resultado.
    fn render_previews(&self) {
        let scene = self.scene.lock().clone();
        let canvases = self.preview_canvases.lock().clone();
        for canvas in canvases {
            let Some(&(w, h)) = self.preview_sizes.lock().get(&canvas) else { continue };
            if w == 0 || h == 0 {
                continue;
            }
            let (w, h) = (w.min(MAX_PREVIEW_SIDE), h.min(MAX_PREVIEW_SIDE));
            let slots = self.source_slots.lock().clone();
            let bgra = self.compositor.lock().render(&scene, canvas, self.canvas_size(canvas), (w, h), &slots);
            let Some(rgba) = image::RgbaImage::from_raw(w, h, bgra) else { continue };
            // GPUI espera los bytes en orden BGRA aunque el contenedor se llame RGBA.
            let image = Arc::new(gpui_kit::RenderImage::new(vec![image::Frame::new(rgba)]));
            if let Some(old) = self.frames.lock().insert(canvas, PixelBuffer(image)) {
                self.retired.lock().push(old.0);
            }
        }
        let _ = self.preview_tx.try_send(());
    }
}

fn render_loop(inner: Arc<Inner>) {
    let mut drawn = u64::MAX;
    while !inner.stop.load(Ordering::Acquire) {
        let generation = inner.generation.load(Ordering::Acquire);
        if generation != drawn {
            drawn = generation;
            inner.render_previews();
        }
        std::thread::sleep(Duration::from_millis(33));
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

impl Engine {
    /// Crea el motor. Devuelve también el canal que avisa a la UI de que hay un
    /// frame de vista previa nuevo (en este hito, nunca llega ninguno).
    pub fn new(config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        let inner = Arc::new(Inner {
            scene: Mutex::new(Arc::new(config.active_scene().clone())),
            chat_messages: Mutex::default(),
            mixer: Mixer::start(),
            in_transition: AtomicBool::new(false),
            preview_seen_ns: AtomicU64::new(0),
            preview_tx,
            video: Mutex::new((config.video.width, config.video.height)),
            vertical: Mutex::new(None),
            preview_canvases: Mutex::new(vec![Canvas::Main]),
            preview_sizes: Mutex::default(),
            frames: Mutex::default(),
            retired: Mutex::default(),
            compositor: Mutex::default(),
            generation: Arc::new(AtomicU64::new(0)),
            stop: AtomicBool::new(false),
            captures: Mutex::default(),
            source_slots: Mutex::default(),
            sync_lock: Mutex::new(()),
            capture_fps: AtomicU32::new(config.video.fps.max(1)),
            stream: Mutex::new(None),
            workers: OutputWorkers::default(),
            audio_sessions: Mutex::default(),
        });
        let worker = inner.clone();
        platform::process::spawn_detached("preview", move || render_loop(worker));
        let capturer = inner.clone();
        platform::process::spawn_detached("capture-sync", move || capturer.sync_captures());
        (Self { inner }, preview_rx)
    }

    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.inner.mixer
    }

    pub fn set_chat_messages(&self, messages: Vec<ChatMessage>) {
        *self.inner.chat_messages.lock() = Arc::new(messages);
    }

    pub fn chat_messages(&self) -> Arc<Vec<ChatMessage>> {
        self.inner.chat_messages.lock().clone()
    }

    pub fn set_chat_highlight(&self, _chat: Option<ChatHighlight>) {}

    pub fn set_twitch_alert(&self, _alert: Option<TwitchAlert>) {}

    pub fn set_scene(&self, scene: &Scene) {
        *self.inner.scene.lock() = Arc::new(scene.clone());
        self.inner.touch();
        self.sync_captures_in_background();
    }

    /// Arrancar una captura tarda: se hace fuera del hilo de la interfaz.
    fn sync_captures_in_background(&self) {
        let inner = self.inner.clone();
        platform::process::spawn_detached("capture-sync", move || inner.sync_captures());
    }

    pub fn set_scenes(&self, _scenes: &[Scene]) {}

    /// Mueve una fuente sin pasar por la escena completa (arrastrar en la vista previa).
    pub fn set_source_geometry(&self, id: u64, canvas: Canvas, rect: Rect, crop: Crop) {
        {
            let mut guard = self.inner.scene.lock();
            let scene = Arc::make_mut(&mut guard);
            let Some(source) = scene.sources.iter_mut().find(|s| s.id == id) else { return };
            let mut layout = source.layout(canvas);
            (layout.x, layout.y, layout.w, layout.h) = rect;
            layout.crop = crop;
            source.set_layout(canvas, layout);
        }
        self.inner.touch();
    }

    pub fn set_hide_notifications(&self, _on: bool) {}

    pub fn set_transition(&self, _transition: TransitionSettings) {}

    pub fn in_transition(&self) -> bool {
        self.inner.in_transition.load(Ordering::Relaxed)
    }

    pub fn set_video(&self, video: &VideoSettings) {
        *self.inner.video.lock() = (video.width, video.height);
        self.inner.capture_fps.store(video.fps.max(1), Ordering::Relaxed);
        self.inner.touch();
    }

    pub fn set_vertical(&self, size: Option<(u32, u32)>) {
        *self.inner.vertical.lock() = size;
        self.inner.touch();
    }

    pub fn set_preview_canvases(&self, canvases: &[Canvas]) {
        *self.inner.preview_canvases.lock() = canvases.to_vec();
        self.inner.touch();
    }

    /// Vuelve a abrir las capturas de pantalla (por ejemplo al cambiar de monitor).
    pub fn restart_capture(&self, _kind: &SourceKind) {
        let stopped: Vec<DisplayCapture> = {
            let mut captures = self.inner.captures.lock();
            captures.drain().map(|(_, capture)| capture).collect()
        };
        self.inner.source_slots.lock().clear();
        drop(stopped);
        self.sync_captures_in_background();
    }

    pub fn apply_audio(&self, audio: &AudioSettings) {
        let mixer = &self.inner.mixer;
        mixer.mic.set_volume(audio.mic_volume);
        mixer.mic.set_muted(audio.mic_muted);
        mixer.mic.set_voice_processing(audio.voice_processing);
        mixer.system.set_volume(audio.system_volume);
        mixer.system.set_muted(audio.system_muted);
        let mut sessions = self.inner.audio_sessions.lock();
        // Micrófono
        let want_mic = audio.mic_enabled.then(|| audio.mic_device.clone());
        let have_mic = sessions.mic.as_ref().map(|(device, _)| device.clone());
        if want_mic != have_mic {
            if let Some((_, old)) = sessions.mic.take() {
                platform::process::spawn_detached("midulive-close-capture", move || drop(old));
            }
            mixer.mic.clear();
            if let Some(device) = want_mic
                && let Some(capture) = Capture::start(Source::Microphone(device.clone()), mixer.mic.clone())
            {
                sessions.mic = Some((device, capture));
            }
        }
        // Sonido del sistema
        if audio.system_enabled != sessions.system.is_some() {
            if let Some(old) = sessions.system.take() {
                platform::process::spawn_detached("midulive-close-capture", move || drop(old));
            }
            mixer.system.clear();
            if audio.system_enabled {
                sessions.system = Capture::start(Source::System, mixer.system.clone());
            }
        }
    }

    /// Reabre el micrófono o el sonido del sistema si su dispositivo dejó de entregar audio.
    pub fn check_audio_devices(&self) {
        let mixer = &self.inner.mixer;
        let mut sessions = self.inner.audio_sessions.lock();
        if sessions.mic.as_ref().is_some_and(|(_, capture)| capture.failed()) {
            let (device, old) = sessions.mic.take().expect("comprobado arriba");
            log::info!("Reabriendo el micrófono ({})", device.as_deref().unwrap_or("predeterminado del sistema"));
            platform::process::spawn_detached("midulive-close-capture", move || drop(old));
            mixer.mic.clear();
            if let Some(capture) = Capture::start(Source::Microphone(device.clone()), mixer.mic.clone()) {
                sessions.mic = Some((device, capture));
            }
        }
        if sessions.system.as_ref().is_some_and(Capture::failed) {
            let old = sessions.system.take();
            log::info!("Reabriendo la captura del sonido del sistema");
            platform::process::spawn_detached("midulive-close-capture", move || drop(old));
            mixer.system.clear();
            sessions.system = Capture::start(Source::System, mixer.system.clone());
        }
    }

    pub fn frame_health(&self, scene: &Scene) -> Vec<(u64, FrameHealth)> {
        let slots = self.inner.source_slots.lock();
        scene
            .sources
            .iter()
            .filter(|source| matches!(source.kind, SourceKind::Display { .. }))
            .map(|source| {
                let receiving = slots.get(&source.id).is_some_and(|slot| slot.lock().seq > 0);
                (source.id, if receiving { FrameHealth::Ok } else { FrameHealth::Missing })
            })
            .collect()
    }

    pub fn preview_frame(&self, canvas: Canvas) -> Option<PixelBuffer> {
        self.inner.frames.lock().get(&canvas).cloned()
    }

    pub fn set_preview_size(&self, canvas: Canvas, width: u32, height: u32) {
        if self.inner.preview_sizes.lock().insert(canvas, (width, height)) != Some((width, height)) {
            self.inner.touch();
        }
    }

    /// Imágenes de vista previa ya sustituidas: la UI las saca del atlas de GPUI.
    pub fn take_retired_previews(&self) -> Vec<Arc<gpui_kit::RenderImage>> {
        std::mem::take(&mut *self.inner.retired.lock())
    }

    pub fn preview_seen(&self) {
        self.inner.preview_seen_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    }

    pub fn preview_visible(&self) -> bool {
        false
    }

    pub fn chat_rect(&self, _canvas: Canvas) -> Option<(f32, f32, f32, f32)> {
        None
    }

    pub fn native_size(&self, source_id: u64) -> Option<(f32, f32)> {
        let scene = self.inner.scene.lock().clone();
        let source = scene.sources.iter().find(|s| s.id == source_id)?;
        match &source.kind {
            SourceKind::Image { path } => {
                self.inner.compositor.lock().load(path).map(|b| (b.width as f32, b.height as f32))
            }
            SourceKind::Display { display_id, uuid, .. } => {
                if let Some(slot) = self.inner.source_slots.lock().get(&source_id) {
                    let shot = slot.lock();
                    if shot.seq > 0 {
                        return Some((shot.width as f32, shot.height as f32));
                    }
                }
                let id = devices::resolve_display(*display_id, uuid.as_deref());
                devices::list_shareable().displays.into_iter().find(|d| d.id == id).map(|d| (d.width as f32, d.height as f32))
            }
            _ => None,
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.inner.stream.lock().is_some()
    }

    pub fn is_recording(&self) -> bool {
        false
    }

    pub fn start_stream(&self, config: &Config) -> Result<()> {
        if self.is_streaming() {
            return Ok(());
        }
        // Por ahora sólo el lienzo principal; el vertical llega más adelante.
        let destinations: Vec<Destination> = config
            .destinations
            .iter()
            .filter(|d| d.enabled && d.is_configured())
            .map(Destination::for_stream)
            .filter(|d| config.dest_canvas(d) == Canvas::Main)
            .collect();
        if destinations.is_empty() {
            bail!(tr(
                "No hay destinos activos con servidor y clave. Configúralos en Ajustes → Emisión.",
                "No active destinations with a server and stream key. Set them up in Settings → Stream.",
            ));
        }
        for dest in &destinations {
            super::rtmp::parse_url(&dest.server).map_err(|e| anyhow!("{}: {e}", dest.name))?;
        }
        let (width, height) = *self.inner.video.lock();
        let (width, height) = (width & !1, height & !1);
        let inner = self.inner.clone();
        // La emisión tiene su propio compositor: no compite con el de la vista previa.
        let mut compositor = Compositor::default();
        let render: RenderFrame = Box::new(move |w, h| {
            let scene = inner.scene.lock().clone();
            let slots = inner.source_slots.lock().clone();
            compositor.render(&scene, Canvas::Main, inner.canvas_size(Canvas::Main), (w, h), &slots)
        });
        let names: Vec<&str> = destinations.iter().map(|d| d.name.as_str()).collect();
        log::info!(
            "Emisión iniciada: {} · {width}×{height}@{} · H.264 (software) {} kbps",
            names.join(", "),
            config.video.fps,
            config.output.video_bitrate_kbps,
        );
        let params = StreamParams {
            width,
            height,
            fps: config.video.fps,
            video_kbps: config.output.video_bitrate_kbps,
            audio_kbps: config.output.audio_bitrate_kbps,
            destinations,
            auto_reconnect: config.output.auto_reconnect,
        };
        let stream = Stream::start(params, render, self.inner.workers.clone(), self.inner.mixer.clone())
            .map_err(|e| anyhow!(e))?;
        *self.inner.stream.lock() = Some(stream);
        Ok(())
    }

    pub fn add_destination(&self, dest: &Destination, config: &Config) -> Result<()> {
        let guard = self.inner.stream.lock();
        let Some(stream) = guard.as_ref() else { return Ok(()) };
        if !dest.is_configured() {
            bail!(tr("El destino no tiene servidor o clave", "The destination has no server or key"));
        }
        let dest = dest.for_stream();
        if config.dest_canvas(&dest) != Canvas::Main {
            bail!(tr(
                "Emitir el lienzo vertical todavía no está disponible en Windows",
                "Streaming the vertical canvas isn't available on Windows yet"
            ));
        }
        super::rtmp::parse_url(&dest.server).map_err(|e| anyhow!("{}: {e}", dest.name))?;
        stream.add(&dest);
        Ok(())
    }

    pub fn remove_destination(&self, id: u64) {
        if let Some(stream) = self.inner.stream.lock().as_ref() {
            stream.remove(id);
        }
    }

    pub fn resync_stream(&self) -> bool {
        match self.inner.stream.lock().as_ref() {
            Some(stream) => {
                stream.resync();
                true
            }
            None => false,
        }
    }

    pub fn stop_stream(&self) {
        let stream = self.inner.stream.lock().take();
        if let Some(stream) = stream {
            stream.stop();
            log::info!("Emisión detenida");
        }
    }

    pub fn start_record(&self, _config: &Config) -> Result<PathBuf> {
        bail!(not_yet())
    }

    pub fn stop_record(&self) -> Option<PathBuf> {
        None
    }

    /// Picos de audio desde la última lectura (para los vúmetros).
    pub fn levels(&self) -> Levels {
        let mixer = &self.inner.mixer;
        Levels {
            mic: mixer.mic.take_peak(),
            system: mixer.system.take_peak(),
            master: mixer.take_master_peak(),
            mic_live: mixer.mic.is_live(),
            system_live: mixer.system.is_live(),
            mic_clipping: mixer.mic.clipping(),
        }
    }

    pub fn stats(&self) -> Stats {
        let mut stats = Stats::default();
        if let Some(stream) = self.inner.stream.lock().as_ref() {
            stats.streaming = true;
            stats.stream_secs = stream.secs();
            stats.frames_encoded = stream.frames_encoded();
            for dest in stream.destinations() {
                stats.total_kbps += dest.kbps;
                stats.dests.push(DestStats {
                    id: dest.id,
                    state: Some(dest.state),
                    kbps: dest.kbps,
                    dropped_frames: dest.dropped_frames,
                    total_frames: dest.total_frames,
                });
            }
        }
        stats
    }

    pub fn wait_for_outputs(&self) {
        self.inner.workers.wait();
    }

    pub fn shutdown(&self) {
        self.stop_stream();
        *self.inner.audio_sessions.lock() = AudioSessions::default();
        self.inner.stop.store(true, Ordering::Release);
        let stopped: Vec<DisplayCapture> = self.inner.captures.lock().drain().map(|(_, c)| c).collect();
        drop(stopped);
        self.inner.mixer.shutdown();
    }
}
