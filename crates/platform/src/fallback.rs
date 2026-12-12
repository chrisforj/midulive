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
    //! Codificador AAC-LC con FDK AAC (código fuente incluido en `fdk-aac-sys`).

    use fdk_aac::enc::{AudioObjectType, BitRate, ChannelMode, Encoder, EncoderParams, Transport};

    /// Bloque de AAC-LC: 1024 muestras por canal.
    const FRAMES_PER_PACKET: u32 = 1024;
    /// Retardo habitual del codificador AAC-LC de FDK, si no lo informa.
    const DEFAULT_DELAY: u32 = 2048;
    const PARAM_ERROR: i32 = -50;

    pub struct AacEncoder {
        encoder: Encoder,
        sample_rate: u32,
        channels: u32,
        bitrate: u32,
        delay: u32,
        pcm: Vec<i16>,
        out: Vec<u8>,
    }

    fn open(sample_rate: u32, channels: u32, bitrate: u32) -> Result<Encoder, i32> {
        Encoder::new(EncoderParams {
            bit_rate: BitRate::Cbr(bitrate),
            sample_rate,
            transport: Transport::Raw,
            channels: if channels == 1 { ChannelMode::Mono } else { ChannelMode::Stereo },
            audio_object_type: AudioObjectType::Mpeg4LowComplexity,
        })
        .map_err(|e| {
            log::warn!("no se pudo crear el codificador FDK AAC: {e:?}");
            -1
        })
    }

    impl AacEncoder {
        /// Sólo codifica a la misma frecuencia de entrada (la conversión de frecuencia no está disponible).
        pub fn new(
            sample_rate: u32,
            output_rate: u32,
            channels: u32,
            frames_per_packet: u32,
            bitrate_bps: u32,
        ) -> Result<Self, i32> {
            if sample_rate != output_rate
                || !(8_000..=96_000).contains(&sample_rate)
                || !(1..=2).contains(&channels)
                || frames_per_packet != FRAMES_PER_PACKET
            {
                return Err(PARAM_ERROR);
            }
            let encoder = open(sample_rate, channels, bitrate_bps)?;
            let delay = encoder.info().map_or(DEFAULT_DELAY, |info| info.nDelay);
            Ok(Self {
                encoder,
                sample_rate,
                channels,
                bitrate: bitrate_bps,
                delay,
                pcm: vec![0; (FRAMES_PER_PACKET * channels) as usize],
                out: vec![0; 8192],
            })
        }

        /// Frames de retardo del codificador.
        pub fn leading_frames(&self) -> u32 {
            self.delay
        }

        /// Codifica exactamente un bloque (1024 frames intercalados).
        /// Devuelve el paquete AAC crudo, o `None` si el codificador aún lo retiene.
        pub fn encode(&mut self, pcm: &[f32]) -> Result<Option<&[u8]>, i32> {
            if pcm.len() != self.pcm.len() {
                return Err(PARAM_ERROR);
            }
            for (out, &sample) in self.pcm.iter_mut().zip(pcm) {
                *out = (sample.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            }
            let info = self.encoder.encode(&self.pcm, &mut self.out).map_err(|e| {
                log::warn!("error de FDK AAC: {e:?}");
                -1
            })?;
            Ok((info.output_size > 0).then(|| &self.out[..info.output_size]))
        }

        /// Descarta lo que retiene el codificador (tras una discontinuidad).
        pub fn reset(&mut self) {
            if let Ok(fresh) = open(self.sample_rate, self.channels, self.bitrate) {
                self.encoder = fresh;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn sine_block(start: usize) -> Vec<f32> {
            (0..FRAMES_PER_PACKET as usize)
                .flat_map(|i| {
                    let t = (start + i) as f32 / 48_000.0;
                    let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5;
                    [v, v]
                })
                .collect()
        }

        #[test]
        fn encodes_a_second_of_audio_near_the_requested_bitrate() {
            let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).unwrap();
            assert!(encoder.leading_frames() > 0);
            let (mut bytes, mut packets) = (0usize, 0usize);
            for block in 0..94 {
                if let Some(packet) = encoder.encode(&sine_block(block * 1024)).unwrap() {
                    bytes += packet.len();
                    packets += 1;
                }
            }
            assert!(packets >= 90, "casi un paquete por bloque, salieron {packets}");
            let seconds = 94.0 * 1024.0 / 48_000.0;
            let measured = bytes as f64 * 8.0 / seconds / 1000.0;
            assert!((90.0..=170.0).contains(&measured), "~128 kbps pedidos, salieron {measured:.0}");
        }

        #[test]
        fn rejects_unsupported_setups_and_wrong_block_sizes() {
            assert!(AacEncoder::new(48_000, 44_100, 2, 1024, 128_000).is_err());
            assert!(AacEncoder::new(48_000, 48_000, 6, 1024, 128_000).is_err());
            let mut encoder = AacEncoder::new(48_000, 48_000, 2, 1024, 128_000).unwrap();
            assert!(encoder.encode(&[0.0; 10]).is_err());
            encoder.reset();
            assert!(encoder.encode(&sine_block(0)).is_ok());
        }
    }
}
