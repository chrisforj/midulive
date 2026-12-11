// SPDX-License-Identifier: GPL-3.0-only
// Copyright © 2026 Miguel Ángel Durán (midudev). Additional terms under
// section 7 of the license (attribution, trademarks): see NOTICE.md.
//! Implementaciones mínimas para sistemas que no son macOS (Windows).
//!
//! Exponen la misma API que los módulos de macOS con lo que se puede hacer
//! sin ningún framework del sistema. Lo que depende del sistema (permisos de
//! entrada, calidad de servicio de hilos…) no hace nada hasta que exista su
//! implementación nativa.

pub mod process {
    /// Lanza `work` en un hilo con nombre que el resto del programa no espera.
    pub fn spawn_detached(name: &str, work: impl FnOnce() + Send + 'static) {
        if let Err(e) = std::thread::Builder::new().name(name.to_string()).spawn(work) {
            log::warn!("no se pudo crear el hilo {name}: {e}");
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ThreadQos {
        UserInteractive,
        UserInitiated,
        Utility,
    }

    /// Sin equivalente directo todavía: devuelve `false` (no se aplicó).
    pub fn set_thread_qos(_qos: ThreadQos) -> bool {
        false
    }

    pub fn sysctl_string(_name: &str) -> Option<String> {
        None
    }

    pub fn sysctl_u64(_name: &str) -> Option<u64> {
        None
    }

    pub fn is_alive(_pid: u32) -> bool {
        false
    }
}

pub mod input {
    pub const FIRST_EXTRA_BUTTON: i64 = 2;
    pub const PERMISSION_SETTINGS_URL: &str = "";

    /// Atajos con los botones extra del ratón: todavía no disponibles fuera de macOS.
    pub struct MouseButtonHook;

    impl MouseButtonHook {
        pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
            Self
        }
        pub fn set_buttons(&self, _buttons: impl IntoIterator<Item = i64>) {}
        pub fn set_learning(&self, _on: bool) {}
    }

    /// Fuera de macOS no hay un permiso que pedir.
    pub fn has_permission() -> bool {
        true
    }

    pub fn request_permission() {}
}

pub mod cg {
    /// Identificadores de las pantallas activas (todavía sin enumerar fuera de macOS).
    pub fn active_displays() -> Vec<u32> {
        Vec::new()
    }

    pub fn display_uuid(_id: u32) -> String {
        String::new()
    }
}

pub mod fs {
    use std::io;
    use std::path::Path;

    /// El intercambio atómico de carpetas sólo existe en macOS.
    pub fn swap(_a: &Path, _b: &Path) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "swap no disponible en este sistema"))
    }

    pub fn is_writable(_path: &Path) -> bool {
        false
    }
}

pub mod aac {
    /// Codificador AAC: todavía sin implementación fuera de macOS. `new` falla
    /// siempre, así que la emisión de audio no arranca hasta que exista.
    pub struct AacEncoder;

    impl AacEncoder {
        pub fn new(
            _sample_rate: u32,
            _output_rate: u32,
            _channels: u32,
            _block_frames: u32,
            _bitrate: u32,
        ) -> Result<Self, i32> {
            Err(-1)
        }

        pub fn leading_frames(&self) -> u32 {
            0
        }

        pub fn encode(&mut self, _pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
            Err(-1)
        }

        pub fn reset(&mut self) {}
    }
}
