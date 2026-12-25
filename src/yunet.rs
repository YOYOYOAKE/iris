use std::io::Cursor;
use std::sync::{Arc, LazyLock};
use tract_onnx::prelude::*;

const YUNET_ONNX: &[u8] = include_bytes!("../models/face_detection_yunet_2023mar.onnx");

/// Approximate linear-IR -> sRGB gamma curve (x^0.45) LUT.
static GAMMA_LUT: LazyLock<[u8; 256]> = LazyLock::new(|| {
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = (((i as f32 / 255.0).powf(0.45)) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
    }
    lut
});

pub const INPUT_W: usize = 640;
/// YuNet 2023mar ONNX was exported with fixed 640x640 input shape.
pub const INPUT_H: usize = 640;

pub struct YuNet {
    model: Arc<TypedRunnableModel>,
    cls_indices: Vec<usize>,
    obj_indices: Vec<usize>,
}

impl YuNet {
    pub fn load() -> TractResult<Self> {
        let mut cursor = Cursor::new(YUNET_ONNX);
        let raw = tract_onnx::onnx().model_for_read(&mut cursor)?;

        // Identify output indices for cls_{8,16,32} and obj_{8,16,32}
        let mut cls_indices = Vec::new();
        let mut obj_indices = Vec::new();
        for (i, outlet) in raw.outputs.iter().enumerate() {
            let name = raw.node(outlet.node).name.as_str();
            if name.starts_with("cls_") {
                cls_indices.push((name.to_string(), i));
            } else if name.starts_with("obj_") {
                obj_indices.push((name.to_string(), i));
            }
        }
        cls_indices.sort_by(|a, b| a.0.cmp(&b.0));
        obj_indices.sort_by(|a, b| a.0.cmp(&b.0));

        let cls_indices: Vec<usize> = cls_indices.into_iter().map(|(_, i)| i).collect();
        let obj_indices: Vec<usize> = obj_indices.into_iter().map(|(_, i)| i).collect();

        let typed = raw
            .with_input_fact(0, f32::fact([1, 3, INPUT_H, INPUT_W]).into())?
            .into_optimized()?
            .into_runnable()?;

        Ok(Self {
            model: typed,
            cls_indices,
            obj_indices,
        })
    }

    /// Run Gamma 0.45 + YuNet on a Gray8 frame and return max face confidence score in [0.0, 1.0].
    pub fn detect_best_score(&self, gray: &[u8], width: usize, height: usize) -> TractResult<f32> {
        let lut = &*GAMMA_LUT;

        // Build [1, 3, INPUT_H, INPUT_W] NCHW tensor (grayscale replicated across B, G, R; 0..255)
        let plane_len = INPUT_H * INPUT_W;
        let mut input_vec = vec![0.0f32; 3 * plane_len];
        let copy_w = width.min(INPUT_W);
        let copy_h = height.min(INPUT_H);
        let pad_left = (INPUT_W - copy_w) / 2;
        let pad_top = (INPUT_H - copy_h) / 2;
        for y in 0..copy_h {
            let src_row = &gray[y * width..y * width + copy_w];
            let dst_off = (pad_top + y) * INPUT_W + pad_left;
            for x in 0..copy_w {
                let v = lut[src_row[x] as usize] as f32;
                input_vec[dst_off + x] = v;
                input_vec[plane_len + dst_off + x] = v;
                input_vec[2 * plane_len + dst_off + x] = v;
            }
        }

        let input: Tensor = tract_ndarray::Array4::from_shape_vec(
            (1, 3, INPUT_H, INPUT_W),
            input_vec,
        )?
        .into();

        let outputs = self.model.run(tvec!(input.into()))?;

        let mut best = 0.0f32;
        if !self.cls_indices.is_empty() && self.cls_indices.len() == self.obj_indices.len() {
            for (&ci, &oi) in self.cls_indices.iter().zip(self.obj_indices.iter()) {
                let cls = outputs[ci].to_plain_array_view::<f32>()?;
                let obj = outputs[oi].to_plain_array_view::<f32>()?;
                for (&c, &o) in cls.iter().zip(obj.iter()) {
                    let s = (c.clamp(0.0, 1.0) * o.clamp(0.0, 1.0)).sqrt();
                    if s > best {
                        best = s;
                    }
                }
            }
        } else {
            // Fallback: assume first 3 outputs are cls_{8,16,32} and next 3 are obj_{8,16,32}
            for s_idx in 0..3.min(outputs.len() / 2) {
                let cls = outputs[s_idx].to_plain_array_view::<f32>()?;
                let obj = outputs[s_idx + 3].to_plain_array_view::<f32>()?;
                for (&c, &o) in cls.iter().zip(obj.iter()) {
                    let s = (c.clamp(0.0, 1.0) * o.clamp(0.0, 1.0)).sqrt();
                    if s > best {
                        best = s;
                    }
                }
            }
        }
        Ok(best)
    }
}
