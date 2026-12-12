//! Captura de pantalla en Windows con Windows.Graphics.Capture.
//!
//! Cada pantalla que se ve en alguna escena tiene su propia sesión de captura.
//! El último frame recibido queda en un `Slot` que lee el compositor.
//! Fuera de Windows el módulo existe, pero la captura siempre falla.

use parking_lot::Mutex;
use std::sync::Arc;

/// Último frame capturado: BGRA sin relleno entre filas.
#[derive(Default)]
pub struct Shot {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// Cuenta los frames recibidos (0: todavía ninguno).
    pub seq: u64,
}

pub type Slot = Arc<Mutex<Shot>>;

/// Se llama cada vez que llega un frame nuevo.
pub type Notify = Arc<dyn Fn() + Send + Sync>;

#[cfg(windows)]
mod imp {
    use super::{Notify, Slot};
    use std::time::Duration;
    use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
    use windows_capture::frame::Frame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
        SecondaryWindowSettings, Settings,
    };

    pub struct Flags {
        slot: Slot,
        notify: Notify,
    }

    pub struct Handler {
        slot: Slot,
        notify: Notify,
    }

    impl GraphicsCaptureApiHandler for Handler {
        type Flags = Flags;
        type Error = String;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self { slot: ctx.flags.slot, notify: ctx.flags.notify })
        }

        fn on_frame_arrived(&mut self, frame: &mut Frame, _control: InternalCaptureControl) -> Result<(), Self::Error> {
            let mut buffer = frame.buffer().map_err(|e| e.to_string())?;
            let (width, height) = (buffer.width(), buffer.height());
            let pixels = buffer.as_nopadding_buffer().map_err(|e| e.to_string())?;
            {
                let mut shot = self.slot.lock();
                shot.width = width;
                shot.height = height;
                shot.bgra.clear();
                shot.bgra.extend_from_slice(pixels);
                shot.seq += 1;
            }
            (self.notify)();
            Ok(())
        }
    }

    pub struct DisplayCapture {
        control: Option<CaptureControl<Handler, String>>,
        slot: Slot,
    }

    impl DisplayCapture {
        /// `display` es el número de pantalla que da `devices` (empieza en 1).
        pub fn start(display: u32, cursor: bool, fps: u32, notify: Notify) -> Result<Self, String> {
            let monitor = Monitor::from_index(display as usize).map_err(|e| e.to_string())?;
            let slot: Slot = Slot::default();
            let cursor = if cursor { CursorCaptureSettings::WithCursor } else { CursorCaptureSettings::WithoutCursor };
            let interval = Duration::from_millis(1000 / u64::from(fps.clamp(1, 120)));
            let settings = Settings::new(
                monitor,
                cursor,
                DrawBorderSettings::Default,
                SecondaryWindowSettings::Default,
                MinimumUpdateIntervalSettings::Custom(interval),
                DirtyRegionSettings::Default,
                ColorFormat::Bgra8,
                Flags { slot: slot.clone(), notify },
            );
            let control = Handler::start_free_threaded(settings).map_err(|e| e.to_string())?;
            Ok(Self { control: Some(control), slot })
        }

        pub fn slot(&self) -> Slot {
            self.slot.clone()
        }
    }

    impl Drop for DisplayCapture {
        fn drop(&mut self) {
            if let Some(control) = self.control.take()
                && let Err(e) = control.stop()
            {
                log::warn!("al detener la captura de pantalla: {e}");
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Notify, Slot};

    pub struct DisplayCapture {
        slot: Slot,
    }

    impl DisplayCapture {
        pub fn start(_display: u32, _cursor: bool, _fps: u32, _notify: Notify) -> Result<Self, String> {
            Err("la captura de pantalla sólo existe en Windows por ahora".to_string())
        }

        pub fn slot(&self) -> Slot {
            self.slot.clone()
        }
    }
}

pub use imp::DisplayCapture;
