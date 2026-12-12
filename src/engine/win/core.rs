//! Motor de Windows (hito 1): la interfaz funciona entera, pero todavía no hay
//! captura, composición ni codificador de vídeo, así que no se puede emitir.
//!
//! Expone la misma API que el motor de macOS (`engine::core`). Cada pieza que
//! falta se sustituye aquí por la real en los hitos siguientes: captura de
//! pantalla, codificador NVENC y salida RTMP, y después audio y cámara.

use super::audio::Mixer;
use super::compositor::Compositor;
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
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    /// Sube con cada cambio que obliga a volver a dibujar.
    generation: AtomicU64,
    stop: AtomicBool,
}

impl Inner {
    fn touch(&self) {
        self.generation.fetch_add(1, Ordering::Release);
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
            let bgra = self.compositor.lock().render(&scene, canvas, self.canvas_size(canvas), (w, h));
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
            generation: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let worker = inner.clone();
        platform::process::spawn_detached("preview", move || render_loop(worker));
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

    pub fn restart_capture(&self, _kind: &SourceKind) {}

    pub fn apply_audio(&self, _audio: &AudioSettings) {}

    pub fn check_audio_devices(&self) {}

    pub fn frame_health(&self, _scene: &Scene) -> Vec<(u64, FrameHealth)> {
        Vec::new()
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
            _ => None,
        }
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
        self.inner.stop.store(true, Ordering::Release);
        self.inner.mixer.shutdown();
    }
}
