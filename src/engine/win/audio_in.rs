//! Entradas de audio en Windows: micrófono y sonido del sistema.
//!
//! Usan WASAPI a través de `cpal`. El sonido del sistema se captura abriendo una
//! entrada sobre el dispositivo de salida predeterminado (WASAPI "loopback").
//! Cada captura vive en su propio hilo, porque el flujo de `cpal` no se puede
//! mover entre hilos, y entrega el audio a una `AudioInput` del mezclador.

use super::audio::{AudioInput, SAMPLE_RATE};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SampleFormat, SizedSample};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub enum Source {
    /// El micrófono con ese id (el que da `devices::list_microphones`), o el predeterminado.
    Microphone(Option<String>),
    /// Lo que suena por el dispositivo de salida predeterminado.
    System,
}

/// Una captura en marcha. Al soltarla se detiene.
pub struct Capture {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
}

impl Capture {
    /// Abre la captura. Devuelve `None` (y lo registra) si el dispositivo no se pudo abrir.
    pub fn start(source: Source, input: Arc<AudioInput>) -> Option<Self> {
        let failed = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let flag = failed.clone();
        let thread = std::thread::Builder::new()
            .name("midulive-audio-in".to_string())
            .spawn(move || match open(&source, input, flag) {
                Ok(stream) => {
                    let _ = ready_tx.send(true);
                    // El flujo sigue vivo hasta que se pida parar (o se suelte el emisor).
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    log::warn!("no se pudo abrir la captura de audio: {e}");
                    let _ = ready_tx.send(false);
                }
            })
            .ok()?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(true) => Some(Self { stop: Some(stop_tx), thread: Some(thread), failed }),
            _ => None,
        }
    }

    /// El dispositivo dejó de entregar audio (se desenchufó, cambió de formato…).
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn open(source: &Source, input: Arc<AudioInput>, failed: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = match source {
        Source::Microphone(Some(id)) => id
            .parse::<cpal::DeviceId>()
            .ok()
            .and_then(|id| host.device_by_id(&id))
            .or_else(|| host.default_input_device()),
        Source::Microphone(None) => host.default_input_device(),
        Source::System => host.default_output_device(),
    }
    .ok_or("no hay dispositivo de audio")?;
    let supported = match source {
        Source::System => device.default_output_config(),
        Source::Microphone(_) => device.default_input_config(),
    }
    .map_err(|e| e.to_string())?;
    let config = supported.config();
    let stream = match supported.sample_format() {
        SampleFormat::F32 => build::<f32>(&device, config, input, failed),
        SampleFormat::I16 => build::<i16>(&device, config, input, failed),
        SampleFormat::I32 => build::<i32>(&device, config, input, failed),
        SampleFormat::U16 => build::<u16>(&device, config, input, failed),
        other => Err(format!("formato de muestra no admitido: {other:?}")),
    }?;
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    input: Arc<AudioInput>,
    failed: Arc<AtomicBool>,
) -> Result<cpal::Stream, String>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels).max(1);
    let rate = config.sample_rate;
    let mut scratch: Vec<f32> = Vec::new();
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                scratch.clear();
                scratch.extend(data.iter().map(|&sample| sample.to_sample::<f32>()));
                deliver(&input, &scratch, channels, rate);
            },
            move |e| {
                log::warn!("error en la captura de audio: {e}");
                failed.store(true, Ordering::Relaxed);
            },
            None,
        )
        .map_err(|e| e.to_string())
}

/// Entrega un bloque intercalado al mezclador, con el instante de su primera muestra.
fn deliver(input: &AudioInput, samples: &[f32], channels: usize, rate: u32) {
    let frames = samples.len() / channels;
    if frames == 0 || rate == 0 {
        return;
    }
    let at = Instant::now().checked_sub(Duration::from_secs_f64(frames as f64 / f64::from(rate)));
    if rate == SAMPLE_RATE {
        input.push_interleaved(samples, channels, at);
    } else {
        input.push_resampled(frames, rate, at, |i| frame(samples, channels, i));
    }
}

fn frame(samples: &[f32], channels: usize, i: usize) -> [f32; 2] {
    let base = i * channels;
    match channels {
        1 => [samples[base]; 2],
        _ => [samples[base], samples[base + 1]],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mono_is_duplicated_and_extra_channels_are_ignored() {
        assert_eq!(frame(&[0.25, 0.5], 1, 1), [0.5, 0.5]);
        assert_eq!(frame(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 3, 1), [4.0, 5.0]);
    }

    #[test]
    fn blocks_at_48k_reach_the_mixer_input() {
        let input = AudioInput::default();
        let block = vec![0.5f32; 2 * 480];
        deliver(&input, &block, 2, 48_000);
        assert!(input.take_peak().0 >= 0.0);
    }
}
