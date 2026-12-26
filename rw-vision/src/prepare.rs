//! 低光预处理：亮度归一（增益上限）+ 自适应 gamma + LAB-L CLAHE + 轻量双边去噪 + 可选锐化
//! P1.5 提速：LAB f(t) 查表+线性插值（去掉逐像素 cbrt）、增益/gamma 合成单张 256 查表并并入 CLAHE 第一遍、
//! CLAHE/双边/锐化按行 rayon 并行、LAB 中间量压缩为 6 字节/像素。算法语义与逐像素参考实现保持等价（u8 输出 ±1 内）。
use image::RgbImage;
use rayon::prelude::*;
use std::sync::OnceLock;
use crate::config::LowLightConfig;

#[inline]
pub fn luma_u8(r: u8, g: u8, b: u8) -> f32 {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32
}

pub fn mean_luma(img: &RgbImage) -> f32 {
    let n = img.width() as usize * img.height() as usize;
    if n == 0 {
        return 0.0;
    }
    let raw = img.as_raw();
    // 固定分块并行求和后按块顺序累加 → 结果与调度无关（确定性）
    let sums: Vec<f64> = raw
        .par_chunks(3 * 3072)
        .map(|block| {
            let mut s = 0f64;
            for px in block.chunks_exact(3) {
                s += luma_u8(px[0], px[1], px[2]) as f64;
            }
            s
        })
        .collect();
    let total: f64 = sums.iter().sum();
    (total / (n as f64) / 255.0) as f32
}

fn gamma_lut(gamma: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let g = gamma.max(0.01);
    for i in 0..256 {
        let v = ((i as f32) / 255.0).powf(g) * 255.0;
        lut[i] = v.round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// 单次并行查表写图
fn apply_lut(img: &RgbImage, lut: &[u8; 256]) -> RgbImage {
    let src = img.as_raw();
    let mut buf = vec![0u8; src.len()];
    const CHUNK: usize = 3 * 3072; // 与 mean_luma 分块一致（像素对齐）
    buf.par_chunks_mut(CHUNK)
        .zip(src.par_chunks(CHUNK))
        .for_each(|(d, s)| {
            for (dd, &v) in d.iter_mut().zip(s.iter()) {
                *dd = lut[v as usize];
            }
        });
    RgbImage::from_raw(img.width(), img.height(), buf).expect("apply_lut buf len")
}

pub fn gamma_adjust(img: &RgbImage, gamma: f32) -> RgbImage {
    let lut = gamma_lut(gamma);
    apply_lut(img, &lut)
}

// ---------- LAB ----------

#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
}

#[inline]
fn linear_to_srgb(c: f32) -> f32 {
    if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
}

#[inline]
fn f_lab(t: f32) -> f32 {
    if t > 0.008856 { t.cbrt() } else { 7.787 * t + 16.0 / 116.0 }
}

#[inline(always)]
fn f_lab_inv(t: f32) -> f32 {
    let t3 = t * t * t;
    if t3 > 0.008856 { t3 } else { (t - 16.0 / 116.0) / 7.787 }
}

fn build_lin_lut() -> [f32; 256] {
    let mut l = [0f32; 256];
    for i in 0..256 {
        l[i] = srgb_to_linear(i as f32 / 255.0);
    }
    l
}

fn build_srgb_lut() -> [f32; 4097] {
    let mut l = [0f32; 4097];
    for i in 0..4097 {
        l[i] = linear_to_srgb(i as f32 / 4096.0) * 255.0;
    }
    l
}

fn lin_lut() -> &'static [f32; 256] {
    static L: OnceLock<[f32; 256]> = OnceLock::new();
    L.get_or_init(build_lin_lut)
}

fn srgb_lut() -> &'static [f32; 4097] {
    static L: OnceLock<[f32; 4097]> = OnceLock::new();
    L.get_or_init(build_srgb_lut)
}

// f_lab 的一维查表：输入 t∈[0,1]（XYZ 归一化后），4097 点 + 线性插值。
// 插值误差量级 ~5e-6（LAB L 误差 <0.002），与逐像素 cbrt 结果在 u8 输出上至多差 1。
const FLAB_MAX: f32 = 1.1;
const FLAB_N: usize = 4097;

fn flab_lut() -> &'static [f32; FLAB_N] {
    static L: OnceLock<[f32; FLAB_N]> = OnceLock::new();
    L.get_or_init(|| {
        let mut l = [0f32; FLAB_N];
        let step = FLAB_MAX / (FLAB_N - 1) as f32;
        for i in 0..FLAB_N {
            l[i] = f_lab(i as f32 * step);
        }
        l
    })
}

#[inline(always)]
fn f_lab_fast(lut: &[f32; FLAB_N], t: f32) -> f32 {
    // t ∈ [0,1]（XYZ 归一化后的值），由上游保证非负；越界只可能在 max 端
    let x = (t.max(0.0)) * ((FLAB_N - 1) as f32 / FLAB_MAX);
    let i = x as usize;
    if i >= FLAB_N - 1 {
        return lut[FLAB_N - 1];
    }
    let f = x - i as f32;
    lut[i] + (lut[i + 1] - lut[i]) * f
}

#[inline(always)]
fn lab_to_rgb(l: f32, a: f32, b: f32, sl: &[f32; 4097]) -> [u8; 3] {
    let fy = (l + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let x = f_lab_inv(fx) * 0.95047;
    let y = f_lab_inv(fy);
    let z = f_lab_inv(fz) * 1.08883;
    let rl = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let gl = -0.9692660 * x + 1.8760108 * y + 0.0415560 * z;
    let bl = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    let idx = |v: f32| -> usize { ((v.clamp(0.0, 1.0)) * 4096.0).round() as usize };
    [
        sl[idx(rl)].round().clamp(0.0, 255.0) as u8,
        sl[idx(gl)].round().clamp(0.0, 255.0) as u8,
        sl[idx(bl)].round().clamp(0.0, 255.0) as u8,
    ]
}

// ---------- CLAHE on LAB L ----------

// LAB a/b 保留 f32（避免量化误差在后续锐化中放大到 ±2）
#[derive(Clone, Copy)]
struct LabPx {
    a: f32,
    b: f32,
    q: u8,
}

/// pre_lut：对输入像素字节先做的逐值查表（增益/gamma 合成，通常为恒等表）；
/// 在 sRGB→线性查表处与 lin_lut 复合，免去中间图与单独一遍并行。
fn clahe_lab_l(img: &RgbImage, clip: f32, tiles: usize, pre_lut: &[u8; 256]) -> RgbImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w < 2 || h < 2 {
        // 过小图：逐像素套 pre_lut 后原样返回（与先查表再 CLAHE 语义一致）
        let src = img.as_raw();
        let mut buf = vec![0u8; src.len()];
        for (d, &v) in buf.iter_mut().zip(src.iter()) {
            *d = pre_lut[v as usize];
        }
        return RgbImage::from_raw(img.width(), img.height(), buf).expect("small buf len");
    }
    let tiles = tiles.max(1);
    let base_lin = lin_lut();
    let sl = srgb_lut();
    let fl = flab_lut();
    let mut lin = [0f32; 256];
    for i in 0..256 {
        lin[i] = base_lin[pre_lut[i] as usize];
    }
    let n = w * h;
    let src = img.as_raw();
    let mut px: Vec<LabPx> = vec![LabPx { a: 0.0, b: 0.0, q: 0 }; n];
    let hist_len = tiles * tiles * 256;

    // pass1：sRGB→线性（LUT）→XYZ→f(t)（LUT+插值）；同时累积各线程局部直方图（整数归约，确定性）
    let hist = px
        .par_chunks_mut(w)
        .with_min_len(32)
        .enumerate()
        .fold(
            || vec![0u32; hist_len],
            |mut hist, (y, row)| {
                let srow = &src[y * w * 3..(y + 1) * w * 3];
                let ty = (y * tiles) / h;
                let trow = &mut hist[ty * tiles * 256..(ty + 1) * tiles * 256];
                for (x, p) in srow.as_chunks::<3>().0.iter().enumerate() {
                    let rl = lin[p[0] as usize];
                    let gl = lin[p[1] as usize];
                    let bl = lin[p[2] as usize];
                    let xx = 0.4124564 * rl + 0.3575761 * gl + 0.1804375 * bl;
                    let yy = 0.2126729 * rl + 0.7151522 * gl + 0.0721750 * bl;
                    let zz = 0.0193339 * rl + 0.1191920 * gl + 0.9503041 * bl;
                    let fx = f_lab_fast(fl, xx * (1.0 / 0.95047));
                    let fy = f_lab_fast(fl, yy);
                    let fz = f_lab_fast(fl, zz * (1.0 / 1.08883));
                    let l = 116.0 * fy - 16.0;
                    let q = ((l / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                    let tx = (x * tiles) / w;
                    trow[tx * 256 + q as usize] += 1;
                    let a = 500.0 * (fx - fy);
                    let b = 200.0 * (fy - fz);
                    row[x] = LabPx { a, b, q };
                }
                hist
            },
        )
        .reduce(
            || vec![0u32; hist_len],
            |mut a, b| {
                for (x, y) in a.iter_mut().zip(b.iter()) {
                    *x += *y;
                }
                a
            },
        );
    let mut hist = hist;
    // per-tile clip + LUT
    let avg_tile = (n as f32 / (tiles * tiles) as f32).max(1.0);
    let clip_limit = ((clip.max(0.0) * avg_tile) / 256.0).max(1.0) as u32;
    let mut luts = vec![0u8; tiles * tiles * 256];
    for t in 0..(tiles * tiles) {
        let base = t * 256;
        let mut excess = 0u32;
        let mut total = 0u32;
        for i in 0..256 {
            let c = hist[base + i];
            total += c;
            if c > clip_limit {
                excess += c - clip_limit;
                hist[base + i] = clip_limit;
            }
        }
        let inc = excess / 256;
        let rem = excess % 256;
        for i in 0..256 {
            hist[base + i] += inc;
            if (i as u32) < rem {
                hist[base + i] += 1;
            }
        }
        let mut cdf = 0u32;
        for i in 0..256 {
            cdf += hist[base + i];
            let v = if total > 0 { (cdf as f32 / total as f32) * 255.0 } else { i as f32 };
            luts[base + i] = v.round().clamp(0.0, 255.0) as u8;
        }
    }

    // 列插值权重预计算
    let tx_max = (tiles - 1) as f32;
    let mut xs: Vec<(u16, u16, f32)> = vec![(0, 0, 0.0); w];
    for x in 0..w {
        let fx = (((x as f32 + 0.5) * tiles as f32) / w as f32 - 0.5).clamp(0.0, tx_max);
        let x0 = fx.floor() as usize;
        let x1 = (x0 + 1).min(tiles - 1);
        xs[x] = (x0 as u16, x1 as u16, fx - x0 as f32);
    }

    // pass2：双线性插值取各 tile LUT → LAB L' → 转回 sRGB
    let mut buf = vec![0u8; w * h * 3];
    buf.par_chunks_mut(w * 3).enumerate().for_each(|(y, out_row)| {
        let fy = (((y as f32 + 0.5) * tiles as f32) / h as f32 - 0.5).clamp(0.0, tx_max);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(tiles - 1);
        let wy = fy - y0 as f32;
        let prow = &px[y * w..(y + 1) * w];
        let out_pxs = out_row.as_chunks_mut::<3>().0;
        for (x, (out_px, p)) in out_pxs.iter_mut().zip(prow.iter()).enumerate() {
            let q = p.q as usize;
            let (x0, x1, wx) = xs[x];
            let (x0, x1) = (x0 as usize, x1 as usize);
            let g00 = luts[(y0 * tiles + x0) * 256 + q] as f32;
            let g10 = luts[(y0 * tiles + x1) * 256 + q] as f32;
            let g01 = luts[(y1 * tiles + x0) * 256 + q] as f32;
            let g11 = luts[(y1 * tiles + x1) * 256 + q] as f32;
            let top = g00 * (1.0 - wx) + g10 * wx;
            let bot = g01 * (1.0 - wx) + g11 * wx;
            let val = top * (1.0 - wy) + bot * wy;
            let l_new = (val / 255.0) * 100.0;
            *out_px = lab_to_rgb(l_new, p.a, p.b, sl);
        }
    });
    RgbImage::from_raw(img.width(), img.height(), buf).expect("clahe buf len")
}

// ---------- denoise / sharpen ----------

const SP: [[f32; 3]; 3] = [[1.0, 2.0, 1.0], [2.0, 4.0, 2.0], [1.0, 2.0, 1.0]];

#[inline]
fn fill_lum_row(src: &[u8], y: usize, w: usize, out: &mut [u8]) {
    let srow = &src[y * w * 3..(y + 1) * w * 3];
    for (x, p) in srow.as_chunks::<3>().0.iter().enumerate() {
        out[x] = luma_u8(p[0], p[1], p[2]).round() as u8;
    }
}

fn bilateral3(img: &RgbImage, sigma: f32) -> RgbImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 {
        return img.clone();
    }
    let mut rlut = [0f32; 256];
    for d in 0..256 {
        let x = d as f32;
        rlut[d] = (-(x * x) / (2.0 * sigma * sigma)).exp();
    }
    let src = img.as_raw();
    let mut buf = vec![0u8; w * h * 3];
    // 每工作线程每行只算 3 行亮度（不复用全局 lum 中间图、少一个并行屏障）
    buf.par_chunks_mut(w * 3)
        .enumerate()
        .for_each_init(|| vec![0u8; 3 * w], |scratch, (y, out_row)| {
            let y0 = y.saturating_sub(1);
            let y2 = (y + 1).min(h - 1);
            let (up, rest) = scratch.split_at_mut(w);
            let (mid, down) = rest.split_at_mut(w);
            fill_lum_row(src, y0, w, up);
            fill_lum_row(src, y, w, mid);
            fill_lum_row(src, y2, w, down);
            let lrows: [&[u8]; 3] = [up, mid, down];
            let prows = [y0 * w * 3, y * w * 3, y2 * w * 3];
            let out_pxs = out_row.as_chunks_mut::<3>().0;
            for (x, out_px) in out_pxs.iter_mut().enumerate() {
                let c = mid[x] as i32;
                let xs = [x.saturating_sub(1), x, (x + 1).min(w - 1)];
                let mut acc = [0f32; 3];
                let mut wsum = 0f32;
                for ry in 0..3 {
                    let lrow = lrows[ry];
                    let pro = prows[ry];
                    let sp_row = &SP[ry];
                    for dxi in 0..3 {
                        let nx = xs[dxi];
                        let d = ((lrow[nx] as i32) - c).unsigned_abs() as usize;
                        let wt = sp_row[dxi] * rlut[d.min(255)];
                        let off = pro + nx * 3;
                        acc[0] += src[off] as f32 * wt;
                        acc[1] += src[off + 1] as f32 * wt;
                        acc[2] += src[off + 2] as f32 * wt;
                        wsum += wt;
                    }
                }
                if wsum > 0.0 {
                    out_px[0] = (acc[0] / wsum).round().clamp(0.0, 255.0) as u8;
                    out_px[1] = (acc[1] / wsum).round().clamp(0.0, 255.0) as u8;
                    out_px[2] = (acc[2] / wsum).round().clamp(0.0, 255.0) as u8;
                } else {
                    let off = (y * w + x) * 3;
                    out_px[0] = src[off];
                    out_px[1] = src[off + 1];
                    out_px[2] = src[off + 2];
                }
            }
        });
    RgbImage::from_raw(img.width(), img.height(), buf).expect("bilateral buf len")
}

fn unsharp(img: &RgbImage, amount: f32) -> RgbImage {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w == 0 || h == 0 {
        return img.clone();
    }
    let src = img.as_raw();
    let mut buf = vec![0u8; w * h * 3];
    buf.par_chunks_mut(w * 3).enumerate().for_each(|(y, out_row)| {
        let y0 = y.saturating_sub(1) * w * 3;
        let y1 = y * w * 3;
        let y2 = (y + 1).min(h - 1) * w * 3;
        let out_pxs = out_row.as_chunks_mut::<3>().0;
        for (x, out_px) in out_pxs.iter_mut().enumerate() {
            let x0 = x.saturating_sub(1);
            let x2 = (x + 1).min(w - 1);
            let mut acc = [0f32; 3];
            for row_base in [y0, y1, y2] {
                for nx in [x0, x, x2] {
                    let off = row_base + nx * 3;
                    acc[0] += src[off] as f32;
                    acc[1] += src[off + 1] as f32;
                    acc[2] += src[off + 2] as f32;
                }
            }
            let ro = y1 + x * 3;
            for k in 0..3 {
                let orig = src[ro + k] as f32;
                let blur = acc[k] / 9.0;
                out_px[k] = (orig + amount * (orig - blur)).round().clamp(0.0, 255.0) as u8;
            }
        }
    });
    RgbImage::from_raw(img.width(), img.height(), buf).expect("unsharp buf len")
}

fn gain_lut(gain: f32) -> [u8; 256] {
    let mut gl = [0u8; 256];
    for i in 0..256 {
        gl[i] = ((i as f32) * gain).round().clamp(0.0, 255.0) as u8;
    }
    gl
}

/// 增益查表后的平均亮度（不落中间图）；分块与 mean_luma 相同 → 结果逐位等价
fn mean_luma_after_lut(img: &RgbImage, lut: &[u8; 256]) -> f32 {
    let n = img.width() as usize * img.height() as usize;
    if n == 0 {
        return 0.0;
    }
    let sums: Vec<f64> = img
        .as_raw()
        .par_chunks(3 * 3072)
        .map(|block| {
            let mut s = 0f64;
            for px in block.chunks_exact(3) {
                s += luma_u8(lut[px[0] as usize], lut[px[1] as usize], lut[px[2] as usize]) as f64;
            }
            s
        })
        .collect();
    let total: f64 = sums.iter().sum();
    (total / (n as f64) / 255.0) as f32
}

pub fn enhance_low_light(img: &RgbImage, cfg: &LowLightConfig) -> RgbImage {
    if !cfg.enabled || img.is_empty() {
        return img.clone();
    }
    let l0 = mean_luma(img);
    let mut comp = [0u8; 256];
    for i in 0..256 {
        comp[i] = i as u8;
    }
    if l0 > 1e-4 && l0 < cfg.target_luma {
        let gain = (cfg.target_luma / l0).min(cfg.max_gain);
        if gain > 1.0001 {
            let g = gain_lut(gain);
            let l1 = mean_luma_after_lut(img, &g);
            if l1 > 1e-4 && l1 < cfg.target_luma {
                let gv = (l1 / cfg.target_luma).clamp(0.45, 1.0);
                if gv < 0.999 {
                    let gm = gamma_lut(gv);
                    for i in 0..256 {
                        comp[i] = gm[g[i] as usize];
                    }
                } else {
                    comp = g;
                }
            } else {
                comp = g;
            }
        } else {
            // 增益可忽略：按旧逻辑以 l1 = l0 计算 gamma
            let gv = (l0 / cfg.target_luma).clamp(0.45, 1.0);
            if gv < 0.999 {
                comp = gamma_lut(gv);
            }
        }
    }
    // 增益/gamma 的逐值查表并入 CLAHE 第一遍（等价于先生成中间图再转 LAB）
    let mut out = clahe_lab_l(img, cfg.clahe_clip, 8, &comp);
    if cfg.denoise {
        out = bilateral3(&out, 12.0);
    }
    if cfg.sharpen {
        out = unsharp(&out, 0.6);
    }
    out
}

// 供测试复用：LUT 版 f(t) 数值（不参与其它逻辑）
#[doc(hidden)]
pub fn lab_f_lut_value(t: f32) -> f32 {
    f_lab_fast(flab_lut(), t)
}
