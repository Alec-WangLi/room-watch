//! ArcFace 512 维 embedding（112x112 RGB，NCHW，(x-127.5)/127.5，L2 归一化输出）
use std::path::Path;
use std::sync::OnceLock;
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use crate::align::AlignedFace;
use crate::config::PerfConfig;
use crate::matcher::{Embedding, EMBED_DIM};

pub struct ArcFaceEmbedder {
    session: Session,
}

fn e2s<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn u8_norm_127_5() -> &'static [f32; 256] {
    static L: OnceLock<[f32; 256]> = OnceLock::new();
    L.get_or_init(|| {
        let mut l = [0f32; 256];
        for i in 0..256 {
            l[i] = (i as f32 - 127.5) / 127.5;
        }
        l
    })
}

impl ArcFaceEmbedder {
    pub fn load(env: &Environment, model: &Path, perf: &PerfConfig) -> Result<Self, String> {
        if !model.exists() {
            return Err(format!("recognition model not found: {}", model.display()));
        }
        let intra = crate::resolve_rec_intra_threads(perf);
        let session = crate::build_session(env, model, perf, intra)?;
        Ok(Self { session })
    }

    pub fn embed(&mut self, face: &AlignedFace) -> Result<Embedding, String> {
        const S: usize = 112;
        const PLANE: usize = S * S;
        if face.width != S as u32 || face.height != S as u32 || face.data.len() != 3 * PLANE {
            return Err(format!(
                "aligned face 需为 112x112x3，实际 {}x{} len={}",
                face.width,
                face.height,
                face.data.len()
            ));
        }
        // 像素归一化查表（与 (v-127.5)/127.5 逐值等价），按平面顺序直写
        let nrm = u8_norm_127_5();
        let src = &face.data;
        let mut inp = vec![0f32; 3 * PLANE];
        let (r_plane, rest) = inp.split_at_mut(PLANE);
        let (g_plane, b_plane) = rest.split_at_mut(PLANE);
        for i in 0..PLANE {
            let p = &src[i * 3..i * 3 + 3];
            r_plane[i] = nrm[p[0] as usize];
            g_plane[i] = nrm[p[1] as usize];
            b_plane[i] = nrm[p[2] as usize];
        }
        let tensor = Tensor::from_array((vec![1usize, 3, S, S], inp)).map_err(e2s)?;
        let outputs = self.session.run(ort::inputs![tensor]).map_err(e2s)?;
        let data: &[f32] = outputs[0].try_extract_tensor::<f32>().map_err(e2s)?.1;
        if data.len() != EMBED_DIM {
            return Err(format!("ArcFace 输出维度应为 {EMBED_DIM}，实际 {}", data.len()));
        }
        let mut arr = [0f32; EMBED_DIM];
        arr.copy_from_slice(data);
        Ok(Embedding(arr).l2_normalized())
    }
}
