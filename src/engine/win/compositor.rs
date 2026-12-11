//! Composición en Windows: todavía sin implementar (llega con el motor de vídeo).

use crate::config::Countdown;

/// Tamaño en píxeles de una imagen. Sin decodificador todavía.
pub fn image_size(_path: &str) -> Option<(f32, f32)> {
    None
}

/// Tamaño en lienzo de la caja de una cuenta atrás. Sin motor de texto todavía.
pub fn countdown_size(_countdown: &Countdown) -> Option<(f32, f32)> {
    None
}
