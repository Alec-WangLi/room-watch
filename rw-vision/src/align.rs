//! 关键点对齐（相似变换 + 双线性采样）到 112x112 ArcFace 模板
use image::RgbImage;

pub const ARCFACE_TEMPLATE: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

#[derive(Clone, Debug, PartialEq)]
pub struct AlignedFace {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl AlignedFace {
    pub fn solid(w: u32, h: u32, rgb: [u8; 3]) -> Self {
        let mut data = Vec::with_capacity((w * h * 3) as usize);
        for _ in 0..(w * h) {
            data.extend_from_slice(&rgb);
        }
        Self { width: w, height: h, data }
    }
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.width + x) * 3) as usize;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }
    pub fn gamma(&self, gamma: f32) -> AlignedFace {
        let mut lut = [0u8; 256];
        for i in 0..256 {
            lut[i] = (((i as f32) / 255.0).powf(gamma.max(0.01)) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        let data = self.data.iter().map(|v| lut[*v as usize]).collect();
        AlignedFace { width: self.width, height: self.height, data }
    }
    pub fn to_rgb_image(&self) -> RgbImage {
        RgbImage::from_raw(self.width, self.height, self.data.clone()).expect("aligned face buffer")
    }
}

/// 求 src -> dst 的最小二乘相似变换：dst ≈ [[a,-b],[b,a]] * src + [tx,ty]
pub fn similarity_params(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> Option<[f32; 4]> {
    let (mut msx, mut msy, mut mdx, mut mdy) = (0f32, 0f32, 0f32, 0f32);
    for i in 0..5 {
        msx += src[i][0];
        msy += src[i][1];
        mdx += dst[i][0];
        mdy += dst[i][1];
    }
    msx /= 5.0;
    msy /= 5.0;
    mdx /= 5.0;
    mdy /= 5.0;
    let (mut num_a, mut num_b, mut den) = (0f32, 0f32, 0f32);
    for i in 0..5 {
        let sx = src[i][0] - msx;
        let sy = src[i][1] - msy;
        let dx = dst[i][0] - mdx;
        let dy = dst[i][1] - mdy;
        num_a += dx * sx + dy * sy;
        num_b += sx * dy - sy * dx;
        den += sx * sx + sy * sy;
    }
    if !den.is_finite() || den < 1e-6 {
        return None;
    }
    let a = num_a / den;
    let b = num_b / den;
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let tx = mdx - (a * msx - b * msy);
    let ty = mdy - (b * msx + a * msy);
    Some([a, b, tx, ty])
}

fn bilinear(img: &RgbImage, x: f32, y: f32) -> [u8; 3] {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let get = |ix: i32, iy: i32, c: usize| -> f32 {
        img.get_pixel(ix.clamp(0, w - 1) as u32, iy.clamp(0, h - 1) as u32)[c] as f32
    };
    let mut out = [0u8; 3];
    for c in 0..3 {
        let v00 = get(x0, y0, c);
        let v10 = get(x0 + 1, y0, c);
        let v01 = get(x0, y0 + 1, c);
        let v11 = get(x0 + 1, y0 + 1, c);
        let top = v00 * (1.0 - fx) + v10 * fx;
        let bot = v01 * (1.0 - fx) + v11 * fx;
        out[c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    out
}

pub fn align_face(img: &RgbImage, landmarks: &[[f32; 2]; 5]) -> Option<AlignedFace> {
    if img.is_empty() {
        return None;
    }
    let [a, b, tx, ty] = similarity_params(landmarks, &ARCFACE_TEMPLATE)?;
    let den2 = a * a + b * b;
    if den2 < 1e-9 {
        return None;
    }
    let (w, h) = (img.width() as f32, img.height() as f32);
    let mut data = vec![0u8; 112 * 112 * 3];
    for v in 0..112u32 {
        for u in 0..112u32 {
            let du = u as f32 - tx;
            let dv = v as f32 - ty;
            // 逆变换 R^{-1} = [[a,b],[-b,a]] / (a^2+b^2)
            let sx = (a * du + b * dv) / den2;
            let sy = (-b * du + a * dv) / den2;
            let px = if sx < -0.5 || sy < -0.5 || sx > w - 0.5 || sy > h - 0.5 {
                [0u8; 3]
            } else {
                bilinear(img, sx, sy)
            };
            let off = ((v * 112 + u) * 3) as usize;
            data[off..off + 3].copy_from_slice(&px);
        }
    }
    Some(AlignedFace { width: 112, height: 112, data })
}
