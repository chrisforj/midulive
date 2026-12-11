//! Motor de Windows (hito 1): la interfaz funciona entera, pero todavía no hay
//! captura, composición ni codificador de vídeo, así que no se puede emitir.
//!
//! Expone la misma API que el motor de macOS (`engine::core`). Cada pieza que
//! falta se sustituye aquí por la real en los hitos siguientes: captura de
//! pantalla, codificador NVENC y salida RTMP, y después audio y cámara.

use super::audio::Mixer;
use super::enhanced::EnhancedState;
use super::gpu::{EncoderStatus, GpuStats};
use super::output::DestState;
use super::sys::PixelBuffer;
use crate::config::{
    AudioSettings, Canvas, ChatHighlight, ChatMessage, Config, Crop, Destination, Rect, Scene, SourceKind,
    TransitionSettings, TwitchAlert, VideoSettings,
};
use crate::i18n::tr;
use anyhow::{Result, bail};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

struct Inner {
    scene: Mutex<Arc<Scene>>,
    chat_messages: Mutex<Arc<Vec<ChatMessage>>>,
    mixer: Arc<Mixer>,
    in_transition: AtomicBool,
    preview_seen_ns: AtomicU64,
    /// Se conserva para que el canal de la vista previa no se cierre nunca.
    _preview_tx: async_channel::Sender<()>,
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
            _preview_tx: preview_tx,
        });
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
    }

    pub fn set_scenes(&self, _scenes: &[Scene]) {}

    pub fn set_source_geometry(&self, _id: u64, _canvas: Canvas, _rect: Rect, _crop: Crop) {}

    pub fn set_hide_notifications(&self, _on: bool) {}

    pub fn set_transition(&self, _transition: TransitionSettings) {}

    pub fn in_transition(&self) -> bool {
        self.inner.in_transition.load(Ordering::Relaxed)
    }

    pub fn set_video(&self, _video: &VideoSettings) {}

    pub fn set_vertical(&self, _size: Option<(u32, u32)>) {}

    pub fn set_preview_canvases(&self, _canvases: &[Canvas]) {}

    pub fn restart_capture(&self, _kind: &SourceKind) {}

    pub fn apply_audio(&self, _audio: &AudioSettings) {}

    pub fn check_audio_devices(&self) {}

    pub fn frame_health(&self, _scene: &Scene) -> Vec<(u64, FrameHealth)> {
        Vec::new()
    }

    pub fn preview_frame(&self, _canvas: Canvas) -> Option<PixelBuffer> {
        None
    }

    pub fn set_preview_size(&self, _canvas: Canvas, _width: u32, _height: u32) {}

    pub fn preview_seen(&self) {
        self.inner.preview_seen_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    }

    pub fn preview_visible(&self) -> bool {
        false
    }

    pub fn chat_rect(&self, _canvas: Canvas) -> Option<(f32, f32, f32, f32)> {
        None
    }

    pub fn native_size(&self, _source_id: u64) -> Option<(f32, f32)> {
        None
    }

    pub fn is_streaming(&self) -> bool {
        false
    }

    pub fn is_recording(&self) -> bool {
        false
    }

    pub fn start_stream(&self, _config: &Config) -> Result<()> {
        bail!(not_yet())
    }

    pub fn add_destination(&self, _dest: &Destination, _config: &Config) -> Result<()> {
        bail!(not_yet())
    }

    pub fn remove_destination(&self, _id: u64) {}

    pub fn resync_stream(&self) -> bool {
        false
    }

    pub fn stop_stream(&self) {}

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
        Stats::default()
    }

    pub fn wait_for_outputs(&self) {}

    pub fn shutdown(&self) {
        self.inner.mixer.shutdown();
    }
}
