//! Codificador H.264 por software (OpenH264): el primer paso para emitir desde
//! Windows. El codificador por hardware de NVIDIA (NVENC) lo sustituirá cuando
//! esté listo; la interfaz hacia el resto del motor ya es la que le hará falta.

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, RateControlMode, UsageType,
    VuiConfig,
};
use openh264::formats::YUVSource;

/// Imagen en YUV 4:2:0 (planos separados), lista para el codificador.
pub struct Yuv420 {
    width: usize,
    height: usize,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl Yuv420 {
    fn new(width: usize, height: usize) -> Self {
        Self { width, height, y: vec![16; width * height], u: vec![128; width * height / 4], v: vec![128; width * height / 4] }
    }

    /// Convierte BGRA a YUV con la matriz BT.709 de rango limitado (la de HD).
    fn fill_from_bgra(&mut self, bgra: &[u8]) {
        let (w, h) = (self.width, self.height);
        debug_assert!(bgra.len() >= w * h * 4);
        for row in (0..h).step_by(2) {
            for col in (0..w).step_by(2) {
                let (mut sum_r, mut sum_g, mut sum_b) = (0i32, 0i32, 0i32);
                for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    let i = ((row + dy) * w + col + dx) * 4;
                    let (b, g, r) = (i32::from(bgra[i]), i32::from(bgra[i + 1]), i32::from(bgra[i + 2]));
                    self.y[(row + dy) * w + col + dx] = (16 + ((5983 * r + 20127 * g + 2032 * b + 16384) >> 15)) as u8;
                    sum_r += r;
                    sum_g += g;
                    sum_b += b;
                }
                let c = (row / 2) * (w / 2) + col / 2;
                // La suma son 4 píxeles: se divide entre 4 junto con el desplazamiento.
                let cb = 128 + ((-3296 * sum_r - 11095 * sum_g + 14391 * sum_b + (1 << 16)) >> 17);
                let cr = 128 + ((14391 * sum_r - 13071 * sum_g - 1320 * sum_b + (1 << 16)) >> 17);
                self.u[c] = cb.clamp(16, 240) as u8;
                self.v[c] = cr.clamp(16, 240) as u8;
            }
        }
    }
}

impl YUVSource for Yuv420 {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.y
    }

    fn u(&self) -> &[u8] {
        &self.u
    }

    fn v(&self) -> &[u8] {
        &self.v
    }
}

/// Un frame ya codificado.
pub struct EncodedFrame {
    pub keyframe: bool,
    /// Unidades NAL con prefijo de longitud de 4 bytes (formato AVCC), sin SPS/PPS.
    pub avcc: Vec<u8>,
}

pub struct H264Encoder {
    encoder: Encoder,
    yuv: Yuv420,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl H264Encoder {
    /// `width` y `height` deben ser pares. Un keyframe cada 2 segundos, que es lo que piden Twitch y YouTube.
    pub fn new(width: u32, height: u32, fps: u32, kbps: u32) -> Result<Self, String> {
        if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
            return Err(format!("tamaño de vídeo no válido: {width}x{height}"));
        }
        let fps = fps.clamp(1, 120);
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(kbps.max(100) * 1000))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .profile(Profile::Main)
            .skip_frames(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 2))
            .adaptive_quantization(false)
            .num_threads(4)
            .vui(VuiConfig::bt709());
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config).map_err(|e| e.to_string())?;
        Ok(Self { encoder, yuv: Yuv420::new(width as usize, height as usize), sps: None, pps: None })
    }

    /// El siguiente frame saldrá como keyframe.
    pub fn force_keyframe(&mut self) {
        self.encoder.force_intra_frame();
    }

    /// Codifica un frame BGRA del tamaño del codificador. `None` si el codificador lo salta.
    pub fn encode(&mut self, bgra: &[u8]) -> Result<Option<EncodedFrame>, String> {
        let needed = self.yuv.width * self.yuv.height * 4;
        if bgra.len() < needed {
            return Err(format!("frame incompleto: {} de {needed} bytes", bgra.len()));
        }
        self.yuv.fill_from_bgra(bgra);
        let stream = self.encoder.encode(&self.yuv).map_err(|e| e.to_string())?;
        match stream.frame_type() {
            FrameType::Skip => return Ok(None),
            FrameType::Invalid => return Err("el codificador devolvió un frame no válido".to_string()),
            _ => {}
        }
        let mut avcc = Vec::new();
        let mut keyframe = false;
        for layer_ix in 0..stream.num_layers() {
            let Some(layer) = stream.layer(layer_ix) else { continue };
            for nal_ix in 0..layer.nal_count() {
                let Some(annexb) = layer.nal_unit(nal_ix) else { continue };
                let nal = strip_start_code(annexb);
                let Some(&header) = nal.first() else { continue };
                match header & 0x1F {
                    7 => self.sps = Some(nal.to_vec()),
                    8 => self.pps = Some(nal.to_vec()),
                    // Delimitadores de acceso: no hacen falta en FLV.
                    9 => {}
                    kind => {
                        keyframe |= kind == 5;
                        avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        avcc.extend_from_slice(nal);
                    }
                }
            }
        }
        if avcc.is_empty() {
            return Ok(None);
        }
        Ok(Some(EncodedFrame { keyframe, avcc }))
    }

    /// AVCDecoderConfigurationRecord (con SPS y PPS), disponible tras el primer frame.
    pub fn avc_config(&self) -> Option<Vec<u8>> {
        let (sps, pps) = (self.sps.as_ref()?, self.pps.as_ref()?);
        if sps.len() < 4 {
            return None;
        }
        let mut record = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
        record.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        record.extend_from_slice(sps);
        record.push(1);
        record.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        record.extend_from_slice(pps);
        Some(record)
    }
}

/// Quita el prefijo `00 00 01` o `00 00 00 01` de una unidad NAL.
fn strip_start_code(nal: &[u8]) -> &[u8] {
    if nal.starts_with(&[0, 0, 0, 1]) {
        &nal[4..]
    } else if nal.starts_with(&[0, 0, 1]) {
        &nal[3..]
    } else {
        nal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(width: usize, height: usize, bgr: [u8; 3]) -> Vec<u8> {
        [bgr[0], bgr[1], bgr[2], 255].repeat(width * height)
    }

    #[test]
    fn white_and_black_convert_to_limited_range_bt709() {
        let mut yuv = Yuv420::new(4, 4);
        yuv.fill_from_bgra(&solid(4, 4, [255, 255, 255]));
        assert!(yuv.y.iter().all(|&y| y == 235), "blanco: Y=235, salió {:?}", &yuv.y[..4]);
        assert!(yuv.u.iter().chain(&yuv.v).all(|&c| c == 128), "blanco: sin color");
        yuv.fill_from_bgra(&solid(4, 4, [0, 0, 0]));
        assert!(yuv.y.iter().all(|&y| y == 16));
        // Rojo puro (BGR = 0,0,255): Y bajo y Cr alto.
        yuv.fill_from_bgra(&solid(4, 4, [0, 0, 255]));
        assert!((60..=65).contains(&yuv.y[0]), "rojo Y={}", yuv.y[0]);
        assert!(yuv.v[0] > 200, "rojo Cr={}", yuv.v[0]);
    }

    #[test]
    fn first_frame_is_a_keyframe_with_headers_and_valid_avcc() {
        let (w, h) = (320usize, 180usize);
        let mut encoder = H264Encoder::new(w as u32, h as u32, 30, 1500).unwrap();
        let frame = encoder.encode(&solid(w, h, [200, 80, 20])).unwrap().expect("el primer frame no se salta");
        assert!(frame.keyframe, "el primer frame es un keyframe");
        let config = encoder.avc_config().expect("tras el primer frame hay SPS y PPS");
        assert_eq!(config[0], 1);
        assert_eq!(config[4], 0xFF);
        // El AVCC está formado por NAL con su longitud, sin sobrar ni faltar bytes.
        let mut rest = frame.avcc.as_slice();
        let mut nals = 0;
        while !rest.is_empty() {
            let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            assert!(len > 0 && 4 + len <= rest.len(), "longitud de NAL coherente");
            rest = &rest[4 + len..];
            nals += 1;
        }
        assert!(nals >= 1);
        // Los siguientes frames son inter, y se puede forzar otro keyframe.
        let second = encoder.encode(&solid(w, h, [200, 80, 20])).unwrap();
        if let Some(second) = second {
            assert!(!second.keyframe);
        }
        encoder.force_keyframe();
        let forced = encoder.encode(&solid(w, h, [10, 10, 10])).unwrap().unwrap();
        assert!(forced.keyframe);
    }

    #[test]
    fn odd_sizes_are_rejected() {
        assert!(H264Encoder::new(321, 180, 30, 1500).is_err());
    }
}
