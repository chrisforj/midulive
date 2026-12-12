//! Composición por software para Windows (hito 2a): dibuja las fuentes de la
//! escena en un mapa de bits BGRA. Es la vista previa; la composición para
//! emitir con GPU llega con el codificador.
//!
//! Por ahora dibuja imágenes y colores. El resto de fuentes (pantalla, cámara,
//! texto, chat…) aparecen como una caja gris hasta que tengan su propia pieza.

use super::capture::Slot;
use crate::config::{Canvas, Countdown, Crop, Scene, SourceKind};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

/// Tamaño en píxeles de una imagen (sólo lee la cabecera del archivo).
pub fn image_size(path: &str) -> Option<(f32, f32)> {
    image::image_dimensions(path).ok().map(|(w, h)| (w as f32, h as f32))
}

/// Tamaño en lienzo de la caja de una cuenta atrás. Sin motor de texto todavía.
pub fn countdown_size(_countdown: &Countdown) -> Option<(f32, f32)> {
    None
}

/// Imagen decodificada: BGRA con el alfa ya multiplicado.
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl Bitmap {
    fn decode(path: &str) -> Option<Self> {
        let rgba = image::open(path).ok()?.to_rgba8();
        let (width, height) = rgba.dimensions();
        let mut bgra = rgba.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            let a = u32::from(px[3]);
            let premul = |c: u8| ((u32::from(c) * a + 127) / 255) as u8;
            let (r, g, b) = (premul(px[0]), premul(px[1]), premul(px[2]));
            px[0] = b;
            px[1] = g;
            px[2] = r;
        }
        Some(Self { width, height, bgra })
    }

    fn pixels(&self) -> Pixels<'_> {
        Pixels { width: self.width, height: self.height, bgra: &self.bgra, opaque: false }
    }
}

/// Mapa de bits que se puede dibujar: una imagen decodificada o un frame capturado.
struct Pixels<'a> {
    width: u32,
    height: u32,
    bgra: &'a [u8],
    /// Ignora el canal alfa (una captura de pantalla no tiene transparencia).
    opaque: bool,
}

impl Pixels<'_> {
    fn pixel(&self, x: u32, y: u32) -> [f32; 4] {
        let i = ((y * self.width + x) * 4) as usize;
        let alpha = if self.opaque { 255.0 } else { f32::from(self.bgra[i + 3]) };
        [f32::from(self.bgra[i]), f32::from(self.bgra[i + 1]), f32::from(self.bgra[i + 2]), alpha]
    }
}

type CacheEntry = (Option<SystemTime>, Option<Arc<Bitmap>>);

#[derive(Default)]
pub struct Compositor {
    images: HashMap<String, CacheEntry>,
}

impl Compositor {
    /// La imagen de `path`, decodificada una vez y vuelta a leer si el archivo cambia.
    pub fn load(&mut self, path: &str) -> Option<Arc<Bitmap>> {
        let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if let Some((seen, bitmap)) = self.images.get(path)
            && *seen == modified
        {
            return bitmap.clone();
        }
        let bitmap = Bitmap::decode(path).map(Arc::new);
        if bitmap.is_none() {
            log::warn!("no se pudo leer la imagen {path}");
        }
        self.images.insert(path.to_string(), (modified, bitmap.clone()));
        bitmap
    }

    /// Dibuja `scene` en un mapa BGRA de `out` píxeles. `canvas_size` son las
    /// coordenadas en las que están escritas las posiciones de las fuentes.
    /// `captures` da, para cada fuente de pantalla, el sitio donde llegan sus frames.
    pub fn render(
        &mut self,
        scene: &Scene,
        canvas: Canvas,
        canvas_size: (u32, u32),
        out: (u32, u32),
        captures: &HashMap<u64, Slot>,
    ) -> Vec<u8> {
        let (ow, oh) = (out.0.max(1), out.1.max(1));
        let mut buf = vec![0u8; ow as usize * oh as usize * 4];
        for px in buf.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let sx = ow as f32 / canvas_size.0.max(1) as f32;
        let sy = oh as f32 / canvas_size.1.max(1) as f32;
        for source in &scene.sources {
            let layout = source.layout(canvas);
            if !layout.visible {
                continue;
            }
            let opacity = source.opacity.clamp(0.0, 1.0);
            let dest = Dest { x: layout.x * sx, y: layout.y * sy, w: layout.w * sx, h: layout.h * sy };
            let target = Target { buf: &mut buf, width: ow, height: oh };
            match &source.kind {
                SourceKind::Color { rgb } => {
                    let [r, g, b] = [(rgb >> 16) as u8, (rgb >> 8) as u8, *rgb as u8];
                    fill(target, dest, [b, g, r], opacity);
                }
                SourceKind::Image { path } => match self.load(path) {
                    Some(bitmap) => blit(target, dest, &bitmap.pixels(), layout.crop, opacity),
                    None => fill(target, dest, [0x30, 0x30, 0x30], opacity),
                },
                SourceKind::Display { .. } => {
                    let shot = captures.get(&source.id).map(|slot| slot.lock());
                    match shot.as_deref() {
                        Some(shot) if shot.seq > 0 && !shot.bgra.is_empty() => {
                            let pixels = Pixels { width: shot.width, height: shot.height, bgra: &shot.bgra, opaque: true };
                            blit(target, dest, &pixels, layout.crop, opacity);
                        }
                        _ => fill(target, dest, [0x30, 0x30, 0x30], opacity),
                    }
                }
                _ => fill(target, dest, [0x30, 0x30, 0x30], opacity),
            }
        }
        buf
    }
}

#[derive(Clone, Copy)]
struct Dest {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

struct Target<'a> {
    buf: &'a mut [u8],
    width: u32,
    height: u32,
}

impl Dest {
    /// Rango de píxeles que toca la caja, recortado al mapa.
    fn bounds(&self, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
        if self.w <= 0.0 || self.h <= 0.0 {
            return None;
        }
        let x0 = self.x.floor().max(0.0) as u32;
        let y0 = self.y.floor().max(0.0) as u32;
        let x1 = (self.x + self.w).ceil().min(width as f32).max(0.0) as u32;
        let y1 = (self.y + self.h).ceil().min(height as f32).max(0.0) as u32;
        (x0 < x1 && y0 < y1).then_some((x0, y0, x1, y1))
    }
}

/// Mezcla un píxel premultiplicado `src` (BGRA, 0..255) sobre `dst`.
fn blend(dst: &mut [u8], src: [f32; 4], opacity: f32) {
    let k = 1.0 - src[3] / 255.0 * opacity;
    for c in 0..3 {
        dst[c] = (src[c] * opacity + f32::from(dst[c]) * k).round().clamp(0.0, 255.0) as u8;
    }
    dst[3] = 255;
}

fn fill(target: Target, dest: Dest, bgr: [u8; 3], opacity: f32) {
    let Some((x0, y0, x1, y1)) = dest.bounds(target.width, target.height) else { return };
    let src = [f32::from(bgr[0]), f32::from(bgr[1]), f32::from(bgr[2]), 255.0];
    for y in y0..y1 {
        for x in x0..x1 {
            let i = ((y * target.width + x) * 4) as usize;
            blend(&mut target.buf[i..i + 4], src, opacity);
        }
    }
}

/// Vía rápida: una captura opaca que se dibuja a su tamaño, sin escalar ni mezclar,
/// se copia por filas. Devuelve `false` si el caso no es ése.
fn copy_rows(
    target: &mut Target,
    dest: Dest,
    bitmap: &Pixels,
    (sx0, sy0, sw, sh): (f32, f32, f32, f32),
    opacity: f32,
    (x0, y0, x1, y1): (u32, u32, u32, u32),
) -> bool {
    let whole = |v: f32| v.fract() == 0.0;
    let same_size = (dest.w - sw).abs() < 1e-3 && (dest.h - sh).abs() < 1e-3;
    if !bitmap.opaque || opacity < 0.999 || !same_size || ![dest.x, dest.y, sx0, sy0].into_iter().all(whole) {
        return false;
    }
    let (ox, oy) = (dest.x as i64, dest.y as i64);
    let (stride, bw) = (target.width as usize * 4, bitmap.width as i64);
    for y in y0..y1 {
        let src_y = sy0 as i64 + (i64::from(y) - oy);
        let src_x = sx0 as i64 + (i64::from(x0) - ox);
        let len = (x1 - x0) as usize * 4;
        let src = ((src_y * bw + src_x) * 4) as usize;
        // Se comprueba que la fila cabe antes de copiar.
        let Some(row) = bitmap.bgra.get(src..src + len) else { return true };
        let dst = y as usize * stride + x0 as usize * 4;
        let Some(out) = target.buf.get_mut(dst..dst + len) else { return true };
        out.copy_from_slice(row);
        out.chunks_exact_mut(4).for_each(|px| px[3] = 255);
    }
    true
}

fn blit(mut target: Target, dest: Dest, bitmap: &Pixels, crop: Crop, opacity: f32) {
    let Some((x0, y0, x1, y1)) = dest.bounds(target.width, target.height) else { return };
    let (bw, bh) = (bitmap.width as f32, bitmap.height as f32);
    // Región visible de la imagen (el recorte está en píxeles de la imagen).
    let crop = crop.clamped((bw, bh));
    let (sx0, sy0) = (crop.left, crop.top);
    let (sw, sh) = ((bw - crop.left - crop.right).max(1.0), (bh - crop.top - crop.bottom).max(1.0));
    let (max_x, max_y) = ((sx0 + sw - 1.0).max(sx0), (sy0 + sh - 1.0).max(sy0));
    if copy_rows(&mut target, dest, bitmap, (sx0, sy0, sw, sh), opacity, (x0, y0, x1, y1)) {
        return;
    }
    for y in y0..y1 {
        let v = (y as f32 + 0.5 - dest.y) / dest.h;
        let fy = (sy0 + v * sh - 0.5).clamp(sy0, max_y);
        let (iy, ty) = (fy.floor(), fy.fract());
        let iy1 = (iy + 1.0).min(max_y);
        for x in x0..x1 {
            let u = (x as f32 + 0.5 - dest.x) / dest.w;
            let fx = (sx0 + u * sw - 0.5).clamp(sx0, max_x);
            let (ix, tx) = (fx.floor(), fx.fract());
            let ix1 = (ix + 1.0).min(max_x);
            let p00 = bitmap.pixel(ix as u32, iy as u32);
            let p10 = bitmap.pixel(ix1 as u32, iy as u32);
            let p01 = bitmap.pixel(ix as u32, iy1 as u32);
            let p11 = bitmap.pixel(ix1 as u32, iy1 as u32);
            let mut px = [0.0f32; 4];
            for c in 0..4 {
                let top = p00[c] + (p10[c] - p00[c]) * tx;
                let bottom = p01[c] + (p11[c] - p01[c]) * tx;
                px[c] = top + (bottom - top) * ty;
            }
            let i = ((y * target.width + x) * 4) as usize;
            blend(&mut target.buf[i..i + 4], px, opacity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Source, SourceKind};

    fn solid_png(path: &std::path::Path, w: u32, h: u32, rgba: [u8; 4]) {
        image::RgbaImage::from_pixel(w, h, image::Rgba(rgba)).save(path).unwrap();
    }

    fn px(buf: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * width + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }

    #[test]
    fn image_is_scaled_into_its_rect_over_black() {
        let dir = std::env::temp_dir().join("midulive-compositor-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("red.png");
        solid_png(&path, 4, 4, [255, 0, 0, 255]);

        let mut scene = Scene::new("test");
        let mut source = Source::new("foto", SourceKind::Image { path: path.to_string_lossy().into_owned() }, (10, 10));
        let mut layout = source.layout(Canvas::Main);
        (layout.x, layout.y, layout.w, layout.h) = (100.0, 50.0, 200.0, 100.0);
        source.set_layout(Canvas::Main, layout);
        scene.sources.push(source);

        // Lienzo de 400x200 dibujado a la mitad: la caja queda en (50,25) de 100x50.
        let out = Compositor::default().render(&scene, Canvas::Main, (400, 200), (200, 100), &HashMap::new());
        assert_eq!(px(&out, 200, 100, 50), [0, 0, 255, 255], "dentro de la imagen: rojo (BGRA)");
        assert_eq!(px(&out, 200, 10, 10), [0, 0, 0, 255], "fuera: fondo negro");
        assert_eq!(px(&out, 200, 49, 50), [0, 0, 0, 255], "justo antes de la caja");
        assert_eq!(px(&out, 200, 51, 50), [0, 0, 255, 255], "justo dentro de la caja");
    }

    #[test]
    fn opacity_and_alpha_blend_with_the_background() {
        let dir = std::env::temp_dir().join("midulive-compositor-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("half.png");
        solid_png(&path, 2, 2, [0, 255, 0, 255]);

        let mut scene = Scene::new("test");
        let mut source = Source::new("foto", SourceKind::Image { path: path.to_string_lossy().into_owned() }, (10, 10));
        source.opacity = 0.5;
        let mut layout = source.layout(Canvas::Main);
        (layout.x, layout.y, layout.w, layout.h) = (0.0, 0.0, 10.0, 10.0);
        source.set_layout(Canvas::Main, layout);
        scene.sources.push(source);

        let out = Compositor::default().render(&scene, Canvas::Main, (10, 10), (10, 10), &HashMap::new());
        let [b, g, r, a] = px(&out, 10, 5, 5);
        assert_eq!((b, r, a), (0, 0, 255));
        assert!((126..=129).contains(&g), "verde al 50% sobre negro, salió {g}");
    }

    #[test]
    fn missing_image_does_not_panic_and_draws_a_placeholder() {
        let mut scene = Scene::new("test");
        let mut source = Source::new("rota", SourceKind::Image { path: "/no/existe.png".into() }, (10, 10));
        let mut layout = source.layout(Canvas::Main);
        (layout.x, layout.y, layout.w, layout.h) = (0.0, 0.0, 10.0, 10.0);
        source.set_layout(Canvas::Main, layout);
        scene.sources.push(source);
        let out = Compositor::default().render(&scene, Canvas::Main, (10, 10), (10, 10), &HashMap::new());
        assert_eq!(px(&out, 10, 5, 5), [0x30, 0x30, 0x30, 255]);
    }

    #[test]
    fn captured_screen_is_drawn_opaque_and_missing_frames_show_a_placeholder() {
        use super::super::capture::Shot;
        use parking_lot::Mutex;

        let mut scene = Scene::new("test");
        let kind = SourceKind::Display { display_id: 1, show_cursor: false, uuid: None };
        let mut source = Source::new("pantalla", kind, (4, 4));
        let mut layout = source.layout(Canvas::Main);
        (layout.x, layout.y, layout.w, layout.h) = (0.0, 0.0, 4.0, 4.0);
        source.set_layout(Canvas::Main, layout);
        let id = source.id;
        scene.sources.push(source);

        // Sin frame todavía: caja gris.
        let slot: Slot = Slot::default();
        let mut slots = HashMap::new();
        slots.insert(id, slot.clone());
        let out = Compositor::default().render(&scene, Canvas::Main, (4, 4), (4, 4), &slots);
        assert_eq!(px(&out, 4, 2, 2), [0x30, 0x30, 0x30, 255]);

        // Con un frame azul (BGRA) y alfa 0 (las capturas no lo rellenan): se ve opaco.
        *slot.lock() = Shot { width: 2, height: 2, bgra: [255u8, 0, 0, 0].repeat(4), seq: 1 };
        let _keep: &Mutex<Shot> = &slot;
        let out = Compositor::default().render(&scene, Canvas::Main, (4, 4), (4, 4), &slots);
        assert_eq!(px(&out, 4, 2, 2), [255, 0, 0, 255]);
    }

    #[test]
    fn unscaled_capture_takes_the_fast_path_and_matches_the_slow_one() {
        use super::super::capture::Shot;

        let (w, h) = (6u32, 4u32);
        // Un degradado sin repetir píxeles, con alfa 0 como el de una captura real.
        let bgra: Vec<u8> = (0..w * h).flat_map(|i| [i as u8 * 9, i as u8 * 5, i as u8 * 3, 0]).collect();
        let slot: Slot = Slot::default();
        *slot.lock() = Shot { width: w, height: h, bgra: bgra.clone(), seq: 1 };
        let mut scene = Scene::new("test");
        let mut source = Source::new("pantalla", SourceKind::Display { display_id: 1, show_cursor: false, uuid: None }, (w, h));
        let mut layout = source.layout(Canvas::Main);
        (layout.x, layout.y, layout.w, layout.h) = (0.0, 0.0, w as f32, h as f32);
        source.set_layout(Canvas::Main, layout);
        let slots = HashMap::from([(source.id, slot)]);
        scene.sources.push(source);
        let out = Compositor::default().render(&scene, Canvas::Main, (w, h), (w, h), &slots);
        for i in 0..(w * h) as usize {
            assert_eq!(&out[i * 4..i * 4 + 3], &bgra[i * 4..i * 4 + 3], "píxel {i}");
            assert_eq!(out[i * 4 + 3], 255, "alfa opaco en {i}");
        }
    }
}
