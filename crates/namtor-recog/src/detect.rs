// SPDX-License-Identifier: GPL-3.0-only
//! Face detection via YuNet ONNX model.
//!
//! YuNet outputs face boxes + 5-point landmarks at 3 scales (stride 8/16/32).
//! Post-processing: score threshold → NMS → coordinate transform back to
//! original image space.

use namtor_proto::worker::{ModelSpec, Quant};
use namtor_worker::WorkerError;

#[derive(Debug, Clone, PartialEq)]
pub struct FaceBox {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub score: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Landmarks {
    pub right_eye: (f32, f32),
    pub left_eye: (f32, f32),
    pub nose: (f32, f32),
    pub right_mouth: (f32, f32),
    pub left_mouth: (f32, f32),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Detection {
    pub box_: FaceBox,
    pub landmarks: Landmarks,
}

pub struct FaceDetector {
    backend: namtor_worker::infer_onnx::OnnxCpu,
    loaded: namtor_proto::worker::Loaded,
    score_threshold: f32,
    nms_threshold: f32,
    input_size: (u32, u32),
}

/// Rejects a detector whose `input_size` the model will not accept.
///
/// The backend builds its tensor from the model's own declared input shape,
/// not from `input_size`; `input_size` only decides how the frame is
/// letterboxed. When the two disagree the mismatch surfaces on the first
/// frame as `tensor: Cannot create a tensor from raw data; shape
/// [1, 3, 640, 640] ... is different from the length of the data provided`,
/// which names neither the model nor the setting that is wrong. A model with
/// a dynamic (0) spatial dim accepts whatever it is given and is left alone.
fn check_input_size(
    model_shape: &[u64],
    input_size: (u32, u32),
    model_path: &std::path::Path,
) -> Result<(), WorkerError> {
    // NCHW: [batch, channels, height, width].
    let (Some(&h), Some(&w)) = (model_shape.get(2), model_shape.get(3)) else {
        return Ok(());
    };
    if h == 0 || w == 0 {
        return Ok(());
    }
    let (want_w, want_h) = (input_size.0 as u64, input_size.1 as u64);
    if (w, h) == (want_w, want_h) {
        return Ok(());
    }
    Err(WorkerError::Infer(format!(
        "{} expects {w}x{h} input but the detector was built for {want_w}x{want_h}; \
         they must match or every frame fails at inference",
        model_path.display()
    )))
}

impl FaceDetector {
    pub fn new(model_path: &std::path::Path, input_size: (u32, u32)) -> Result<Self, WorkerError> {
        let mut backend = namtor_worker::infer_onnx::OnnxCpu::new(1);
        let spec = ModelSpec {
            id: "yunet".into(),
            quant: Quant::Fp32,
            sha256: [0; 32],
        };
        let loaded = backend.load_file(model_path, &spec)?;
        check_input_size(&loaded.input_shape, input_size, model_path)?;
        Ok(Self {
            backend,
            loaded,
            score_threshold: 0.6,
            nms_threshold: 0.3,
            input_size,
        })
    }

    pub fn with_thresholds(mut self, score: f32, nms: f32) -> Self {
        self.score_threshold = score;
        self.nms_threshold = nms;
        self
    }

    pub fn detect(
        &mut self,
        frame: &[u8],
        width: u32,
        height: u32,
    ) -> Result<Vec<Detection>, WorkerError> {
        let (iw, ih) = (self.input_size.0 as usize, self.input_size.1 as usize);
        let input = preprocess(frame, width, height, iw, ih);

        let outputs = self.backend.run_multi(&self.loaded, &input)?;
        postprocess_multi(
            &outputs,
            iw,
            ih,
            width,
            height,
            self.score_threshold,
            self.nms_threshold,
        )
    }
}

/// Detector-input pixels per frame pixel: the one factor, the same in both
/// directions, by which a frame is scaled to fit the detector's input. What
/// the scaled frame does not cover — below it or to its right — is padding.
///
/// The frame used to be stretched to the input's shape instead. A 640x360
/// frame in a 640x640 input made every face 1.78 times as tall as it is wide,
/// which is not what the model was trained on.
fn fit_scale(width: u32, height: u32, iw: usize, ih: usize) -> f32 {
    if width == 0 || height == 0 {
        return 1.0;
    }
    (iw as f32 / width as f32).min(ih as f32 / height as f32)
}

pub fn preprocess(frame: &[u8], width: u32, height: u32, iw: usize, ih: usize) -> Vec<u8> {
    let mut input = vec![0f32; 3 * iw * ih];
    let scale = fit_scale(width, height, iw, ih);
    let (fw, fh) = (width as usize, height as usize);
    for y in 0..ih {
        let src_y = (y as f32 / scale) as usize;
        if src_y >= fh {
            // Padding below the frame; the rows are already zero.
            break;
        }
        for x in 0..iw {
            let src_x = (x as f32 / scale) as usize;
            if src_x >= fw {
                break;
            }
            let gray = frame.get(src_y * fw + src_x).map_or(0.0, |&v| v as f32);
            for c in 0..3 {
                input[c * iw * ih + y * iw + x] = gray;
            }
        }
    }
    let mut bytes = Vec::with_capacity(input.len() * 4);
    for v in &input {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

fn postprocess_multi(
    outputs: &std::collections::HashMap<String, Vec<f32>>,
    iw: usize,
    ih: usize,
    orig_w: u32,
    orig_h: u32,
    score_thr: f32,
    nms_thr: f32,
) -> Result<Vec<Detection>, WorkerError> {
    let strides = [8usize, 16, 32];
    let mut candidates: Vec<Detection> = Vec::new();
    // Detector pixels back to frame pixels: the inverse of the scale the
    // frame went in by (`preprocess`).
    let to_frame = 1.0 / fit_scale(orig_w, orig_h, iw, ih);

    for &stride in &strides {
        let gw = iw / stride;
        let gh = ih / stride;
        let count = gw * gh;
        let s = stride as f32;

        let cls_key = format!("cls_{stride}");
        let obj_key = format!("obj_{stride}");
        let bbox_key = format!("bbox_{stride}");
        let kps_key = format!("kps_{stride}");

        let cls = outputs.get(&cls_key);
        let obj = outputs.get(&obj_key);
        let bbox = outputs.get(&bbox_key);
        let kps = outputs.get(&kps_key);

        if cls.is_none() || obj.is_none() || bbox.is_none() {
            continue;
        }

        let cls = cls.ok_or_else(|| WorkerError::Infer("Missing cls output".into()))?;
        let obj = obj.ok_or_else(|| WorkerError::Infer("Missing obj output".into()))?;
        let bbox = bbox.ok_or_else(|| WorkerError::Infer("Missing bbox output".into()))?;

        // Everything below indexes these by grid cell. A model whose outputs
        // do not cover the grid is the wrong model, and has to be an error
        // here: an index out of bounds would abort the daemon.
        let expect = |name: &str, len: usize, per_cell: usize| {
            if len < count * per_cell {
                Err(WorkerError::Infer(format!(
                    "{name} holds {len} values, the {gw}x{gh} grid needs {}",
                    count * per_cell
                )))
            } else {
                Ok(())
            }
        };
        expect(&cls_key, cls.len(), 1)?;
        expect(&obj_key, obj.len(), 1)?;
        expect(&bbox_key, bbox.len(), 4)?;
        if let Some(kps) = kps {
            expect(&kps_key, kps.len(), 10)?;
        }

        for i in 0..count {
            let cls_val = cls[i];
            let obj_val = obj[i];
            let score = cls_val * obj_val;
            // A score that is not a number compares false with everything,
            // the threshold included.
            if score.is_nan() || score < score_thr {
                continue;
            }

            // The grid cell's corner, in detector pixels. Landmarks are
            // offsets from it.
            let cx = (i % gw) as f32 * s;
            let cy = (i / gw) as f32 * s;

            // The box is its centre's offset from the cell and the logarithm
            // of its size, in strides (OpenCV `FaceDetectorYN::postProcess`).
            let centre_x = cx + bbox[i * 4] * s;
            let centre_y = cy + bbox[i * 4 + 1] * s;
            let box_w = bbox[i * 4 + 2].exp() * s;
            let box_h = bbox[i * 4 + 3].exp() * s;

            let x = (centre_x - box_w / 2.0) * to_frame;
            let y = (centre_y - box_h / 2.0) * to_frame;
            let w = box_w * to_frame;
            let h = box_h * to_frame;
            // `exp` overflows on a large output. A box that is not finite is
            // not a face, and in the overlap test it would decide the fate
            // of the real ones.
            if ![x, y, w, h].iter().all(|v| v.is_finite()) || w <= 0.0 || h <= 0.0 {
                continue;
            }

            let mut landmarks = Landmarks {
                right_eye: (0.0, 0.0),
                left_eye: (0.0, 0.0),
                nose: (0.0, 0.0),
                right_mouth: (0.0, 0.0),
                left_mouth: (0.0, 0.0),
            };

            if let Some(kps) = kps {
                let scale_x = to_frame;
                let scale_y = to_frame;
                let points: [(f32, f32); 5] = [
                    (
                        (cx + kps[i * 10] * s) * scale_x,
                        (cy + kps[i * 10 + 1] * s) * scale_y,
                    ),
                    (
                        (cx + kps[i * 10 + 2] * s) * scale_x,
                        (cy + kps[i * 10 + 3] * s) * scale_y,
                    ),
                    (
                        (cx + kps[i * 10 + 4] * s) * scale_x,
                        (cy + kps[i * 10 + 5] * s) * scale_y,
                    ),
                    (
                        (cx + kps[i * 10 + 6] * s) * scale_x,
                        (cy + kps[i * 10 + 7] * s) * scale_y,
                    ),
                    (
                        (cx + kps[i * 10 + 8] * s) * scale_x,
                        (cy + kps[i * 10 + 9] * s) * scale_y,
                    ),
                ];
                landmarks = Landmarks {
                    right_eye: points[0],
                    left_eye: points[1],
                    nose: points[2],
                    right_mouth: points[3],
                    left_mouth: points[4],
                };
            }

            candidates.push(Detection {
                box_: FaceBox { x, y, w, h, score },
                landmarks,
            });
        }
    }

    nms(&mut candidates, nms_thr);
    Ok(candidates)
}

fn nms(dets: &mut Vec<Detection>, threshold: f32) {
    dets.sort_by(|a, b| {
        b.box_
            .score
            .partial_cmp(&a.box_.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut keep = Vec::new();
    while !dets.is_empty() {
        let best = dets.remove(0);
        keep.push(best.clone());
        dets.retain(|d| iou(&best.box_, &d.box_) < threshold);
    }
    *dets = keep;
}

fn iou(a: &FaceBox, b: &FaceBox) -> f32 {
    let ax2 = a.x + a.w;
    let ay2 = a.y + a.h;
    let bx2 = b.x + b.w;
    let by2 = b.y + b.h;
    let ix1 = a.x.max(b.x);
    let iy1 = a.y.max(b.y);
    let ix2 = ax2.min(bx2);
    let iy2 = ay2.min(by2);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let intersection = iw * ih;
    let union = a.w * a.h + b.w * b.h - intersection;
    if union > 0.0 {
        intersection / union
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outputs of a 640x640 YuNet for one face, on the stride-32 grid only:
    /// at column `c`, row `r`, with the given raw box values.
    fn one_face_at_stride_32(
        c: usize,
        r: usize,
        bbox: [f32; 4],
        kps: [f32; 10],
    ) -> std::collections::HashMap<String, Vec<f32>> {
        let cells = 20 * 20;
        let idx = r * 20 + c;
        let mut cls = vec![0.0; cells];
        let mut obj = vec![0.0; cells];
        let mut boxes = vec![0.0; cells * 4];
        let mut points = vec![0.0; cells * 10];
        cls[idx] = 0.9;
        obj[idx] = 0.9;
        boxes[idx * 4..idx * 4 + 4].copy_from_slice(&bbox);
        points[idx * 10..idx * 10 + 10].copy_from_slice(&kps);
        std::collections::HashMap::from([
            ("cls_32".to_string(), cls),
            ("obj_32".to_string(), obj),
            ("bbox_32".to_string(), boxes),
            ("kps_32".to_string(), points),
        ])
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    /// YuNet's box output is the centre's offset from its grid cell and the
    /// logarithm of the size, both in strides (OpenCV `FaceDetectorYN`,
    /// `face_detect.cpp`: `cx = (c + b0) * s`, `w = exp(b2) * s`). It was
    /// read as four edge distances, which gives a box about a third of the
    /// face that grows with the logarithm of its size: measured on the
    /// reference camera, 0.7 % to 2.6 % of the frame however close the
    /// person came, so the wizard said "move closer" until the face no
    /// longer fitted the picture (issue #44).
    #[test]
    fn a_box_is_decoded_as_centre_offset_and_log_size() {
        let outputs =
            one_face_at_stride_32(10, 6, [0.25, -0.5, 4.0_f32.ln(), 5.0_f32.ln()], [0.0; 10]);

        let found = postprocess_multi(&outputs, 640, 640, 640, 640, 0.6, 0.3).unwrap();

        assert_eq!(found.len(), 1);
        let b = &found[0].box_;
        // Centre (10.25, 5.5) strides = (328, 176); size (4, 5) strides.
        assert!(close(b.w, 128.0) && close(b.h, 160.0), "size {b:?}");
        assert!(close(b.x, 264.0) && close(b.y, 96.0), "corner {b:?}");
    }

    /// Two faces on the stride-32 grid of a 640x640 input, each given as
    /// `(column, row, cls, obj, raw box)`.
    fn two_faces(
        a: (usize, usize, f32, f32, [f32; 4]),
        b: (usize, usize, f32, f32, [f32; 4]),
    ) -> std::collections::HashMap<String, Vec<f32>> {
        let cells = 20 * 20;
        let mut cls = vec![0.0; cells];
        let mut obj = vec![0.0; cells];
        let mut boxes = vec![0.0; cells * 4];
        for (c, r, cls_v, obj_v, bbox) in [a, b] {
            let idx = r * 20 + c;
            cls[idx] = cls_v;
            obj[idx] = obj_v;
            boxes[idx * 4..idx * 4 + 4].copy_from_slice(&bbox);
        }
        std::collections::HashMap::from([
            ("cls_32".to_string(), cls),
            ("obj_32".to_string(), obj),
            ("bbox_32".to_string(), boxes),
            ("kps_32".to_string(), vec![0.0; cells * 10]),
        ])
    }

    const ORDINARY_BOX: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

    /// The outputs are indexed by grid cell. A model whose outputs are
    /// shorter than the grid — the wrong file, a truncated one — used to be
    /// an index out of bounds, and release builds abort on panic: the whole
    /// daemon went down with it.
    #[test]
    fn outputs_shorter_than_the_grid_are_an_error_not_a_panic() {
        let mut outputs = one_face_at_stride_32(10, 6, ORDINARY_BOX, [0.0; 10]);
        for key in ["cls_32", "obj_32", "bbox_32", "kps_32"] {
            let mut short = outputs.clone();
            short.insert(key.to_string(), vec![0.5; 7]);
            assert!(
                postprocess_multi(&short, 640, 640, 640, 640, 0.6, 0.3).is_err(),
                "a short {key} must be refused"
            );
        }
        outputs.remove("kps_32");
        assert!(
            postprocess_multi(&outputs, 640, 640, 640, 640, 0.6, 0.3).is_ok(),
            "landmarks are optional; their absence is not an error"
        );
    }

    /// `NaN < threshold` is false, so a score that is not a number used to
    /// pass the threshold.
    #[test]
    fn a_score_that_is_not_a_number_is_not_a_detection() {
        let outputs = two_faces(
            (3, 3, f32::NAN, 0.9, ORDINARY_BOX),
            (10, 6, 0.9, 0.9, ORDINARY_BOX),
        );
        let found = postprocess_multi(&outputs, 640, 640, 640, 640, 0.6, 0.3).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].box_.score.is_finite());
    }

    /// The size is `exp` of a model output and can overflow. A box that is
    /// not finite is not a face, and must not take a real one with it: in
    /// the overlap test such a box compares as overlapping nothing or
    /// everything, depending on the arithmetic.
    #[test]
    fn a_box_that_is_not_finite_is_dropped_and_takes_nothing_with_it() {
        let outputs = two_faces(
            (3, 3, 0.99, 0.99, [0.0, 0.0, 1000.0, 1.0]),
            (10, 6, 0.9, 0.9, ORDINARY_BOX),
        );
        let found = postprocess_multi(&outputs, 640, 640, 640, 640, 0.6, 0.3).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        let b = &found[0].box_;
        assert!(b.x.is_finite() && b.y.is_finite() && b.w.is_finite() && b.h.is_finite());
        assert!(close(b.w, 1.0_f32.exp() * 32.0), "the ordinary face: {b:?}");
    }

    /// A 640x360 frame goes into the 640x640 detector at its own shape, with
    /// the rest of the input left black. It used to be stretched to fill
    /// it, which made every face 1.78 times as tall as it is wide.
    #[test]
    fn a_wide_frame_is_padded_not_stretched() {
        let (w, h) = (640u32, 360u32);
        // Each row has its own grey level, so a stretch is visible.
        let frame: Vec<u8> = (0..h)
            .flat_map(|y| std::iter::repeat_n((y % 251) as u8, w as usize))
            .collect();

        let input = preprocess(&frame, w, h, 640, 640);
        let (samples, _rest) = input[..640 * 640 * 4].as_chunks::<4>();
        let plane: Vec<f32> = samples.iter().map(|b| f32::from_le_bytes(*b)).collect();

        for y in [0usize, 1, 100, 359] {
            assert_eq!(
                plane[y * 640 + 320],
                (y % 251) as f32,
                "row {y} is the frame's row {y}"
            );
        }
        for y in [360usize, 500, 639] {
            assert_eq!(plane[y * 640 + 320], 0.0, "row {y} is padding");
        }
    }

    /// Boxes and landmarks come back in frame pixels through the same
    /// uniform scale the frame went in by.
    #[test]
    fn detections_map_back_through_the_padding() {
        let kps = [0.5, 0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let outputs = one_face_at_stride_32(10, 6, [0.25, -0.5, 4.0_f32.ln(), 5.0_f32.ln()], kps);

        // 640x360 fits a 640x640 input at scale 1: detector pixels are
        // frame pixels.
        let same = postprocess_multi(&outputs, 640, 640, 640, 360, 0.6, 0.3).unwrap();
        let b = &same[0].box_;
        assert!(close(b.w, 128.0) && close(b.h, 160.0), "{b:?}");
        assert!(close(b.x, 264.0) && close(b.y, 96.0), "{b:?}");
        let eye = same[0].landmarks.right_eye;
        assert!(close(eye.0, 336.0) && close(eye.1, 200.0), "{eye:?}");

        // 1280x720 fits at scale 1/2: everything is twice as large in the
        // frame, in both directions alike.
        let half = postprocess_multi(&outputs, 640, 640, 1280, 720, 0.6, 0.3).unwrap();
        let b = &half[0].box_;
        assert!(close(b.w, 256.0) && close(b.h, 320.0), "{b:?}");
        assert!(close(b.x, 528.0) && close(b.y, 192.0), "{b:?}");
        let eye = half[0].landmarks.right_eye;
        assert!(close(eye.0, 672.0) && close(eye.1, 400.0), "{eye:?}");
    }

    #[test]
    fn iou_identical_boxes() {
        let a = FaceBox {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            score: 1.0,
        };
        let b = FaceBox {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            score: 1.0,
        };
        assert!((iou(&a, &b) - 1.0).abs() < 1e-5);
    }

    #[test]
    fn iou_non_overlapping() {
        let a = FaceBox {
            x: 0.0,
            y: 0.0,
            w: 10.0,
            h: 10.0,
            score: 1.0,
        };
        let b = FaceBox {
            x: 20.0,
            y: 20.0,
            w: 10.0,
            h: 10.0,
            score: 1.0,
        };
        assert!((iou(&a, &b)).abs() < 1e-5);
    }

    #[test]
    fn nms_removes_overlapping() {
        let mut dets = vec![
            Detection {
                box_: FaceBox {
                    x: 0.0,
                    y: 0.0,
                    w: 10.0,
                    h: 10.0,
                    score: 0.9,
                },
                landmarks: Landmarks {
                    right_eye: (0.0, 0.0),
                    left_eye: (0.0, 0.0),
                    nose: (0.0, 0.0),
                    right_mouth: (0.0, 0.0),
                    left_mouth: (0.0, 0.0),
                },
            },
            Detection {
                box_: FaceBox {
                    x: 1.0,
                    y: 1.0,
                    w: 10.0,
                    h: 10.0,
                    score: 0.8,
                },
                landmarks: Landmarks {
                    right_eye: (0.0, 0.0),
                    left_eye: (0.0, 0.0),
                    nose: (0.0, 0.0),
                    right_mouth: (0.0, 0.0),
                    left_mouth: (0.0, 0.0),
                },
            },
        ];
        nms(&mut dets, 0.3);
        assert_eq!(dets.len(), 1);
        assert!((dets[0].box_.score - 0.9).abs() < 1e-5);
    }
}
