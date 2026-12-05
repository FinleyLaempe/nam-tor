// SPDX-License-Identifier: GPL-3.0-only
//! Face alignment: 5-point similarity transform to 112×112.
//!
//! Uses the 5 landmarks from YuNet (eyes, nose, mouth corners) to compute a
//! 2D similarity transform (rotation + translation + uniform scale, no shear)
//! and warp the input crop into a standardised 112×112 face crop for the
//! embedding model.
//!
//! Until issue #54 the rotation was computed and then multiplied by zero, so
//! the crop was scaled and shifted but never turned: a tilted head reached
//! the embedder tilted. Embeddings made before and after that fix differ for
//! any face that was not perfectly upright.

use crate::detect::Landmarks;

const DST_CROP_SIZE: u32 = 112;

const DST_POINTS: [(f32, f32); 5] = [
    (38.2946, 51.6963),
    (73.5318, 51.5014),
    (56.0252, 71.7366),
    (41.5493, 92.3655),
    (70.7299, 92.2041),
];

pub fn align_face(frame: &[u8], width: u32, height: u32, landmarks: &Landmarks) -> Vec<u8> {
    let src = [
        landmarks.right_eye,
        landmarks.left_eye,
        landmarks.nose,
        landmarks.right_mouth,
        landmarks.left_mouth,
    ];
    let (scale, rotation, tx, ty) = compute_similarity_transform(&src, &DST_POINTS);
    warp_crop(frame, width, height, scale, rotation, tx, ty, DST_CROP_SIZE)
}

fn compute_similarity_transform(
    src: &[(f32, f32); 5],
    dst: &[(f32, f32); 5],
) -> (f32, f32, f32, f32) {
    let n = src.len() as f32;
    let src_mean = (
        src.iter().map(|p| p.0).sum::<f32>() / n,
        src.iter().map(|p| p.1).sum::<f32>() / n,
    );
    let dst_mean = (
        dst.iter().map(|p| p.0).sum::<f32>() / n,
        dst.iter().map(|p| p.1).sum::<f32>() / n,
    );

    let mut src_demean = [(0.0, 0.0); 5];
    let mut dst_demean = [(0.0, 0.0); 5];
    for i in 0..5 {
        src_demean[i] = (src[i].0 - src_mean.0, src[i].1 - src_mean.1);
        dst_demean[i] = (dst[i].0 - dst_mean.0, dst[i].1 - dst_mean.1);
    }

    // Least-squares similarity in two dimensions. With the points centred,
    // `dot` and `cross` are the sums of the dot and cross products of each
    // source point with its target: together they are the rotation (as a
    // vector of length `norm`), and `norm` over the source's spread is the
    // scale. A reflection cannot come out of this, which is right: a face is
    // never mirrored into place.
    let mut dot = 0.0f32;
    let mut cross = 0.0f32;
    let mut src_spread = 0.0f32;
    for i in 0..5 {
        let (sx, sy) = src_demean[i];
        let (dx, dy) = dst_demean[i];
        dot += sx * dx + sy * dy;
        cross += sx * dy - sy * dx;
        src_spread += sx * sx + sy * sy;
    }
    let norm = dot.hypot(cross);

    // Landmarks that coincide, or that are not numbers, give nothing to fit:
    // fall back to an unrotated, unscaled crop around their centre.
    let (cos_r, sin_r, scale) =
        if norm.is_finite() && src_spread.is_finite() && norm > 1e-6 && src_spread > 1e-6 {
            (dot / norm, cross / norm, norm / src_spread)
        } else {
            (1.0, 0.0, 1.0)
        };

    let rotation = sin_r.atan2(cos_r);
    let tx = dst_mean.0 - scale * (cos_r * src_mean.0 - sin_r * src_mean.1);
    let ty = dst_mean.1 - scale * (sin_r * src_mean.0 + cos_r * src_mean.1);

    (scale, rotation, tx, ty)
}

#[allow(clippy::too_many_arguments)]
fn warp_crop(
    frame: &[u8],
    width: u32,
    height: u32,
    scale: f32,
    rotation: f32,
    tx: f32,
    ty: f32,
    crop_size: u32,
) -> Vec<u8> {
    let cos = rotation.cos() * scale;
    let sin = rotation.sin() * scale;
    let mut output = vec![0u8; (crop_size * crop_size) as usize];
    let w = width as f32;
    let h = height as f32;
    for y in 0..crop_size {
        for x in 0..crop_size {
            let dx = x as f32 - tx;
            let dy = y as f32 - ty;
            let inv_det = cos * cos + sin * sin;
            if inv_det.abs() < 1e-10 {
                continue;
            }
            let src_x = (cos * dx + sin * dy) / inv_det;
            let src_y = (-sin * dx + cos * dy) / inv_det;
            if src_x >= 0.0 && src_x < w && src_y >= 0.0 && src_y < h {
                let ix = src_x as usize;
                let iy = src_y as usize;
                let idx = iy * width as usize + ix;
                if idx < frame.len() {
                    output[y as usize * crop_size as usize + x as usize] = frame[idx];
                }
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The template's landmarks as a camera would see them on a face that is
    /// tilted by `degrees`, `scale` times as large and somewhere else in the
    /// frame.
    fn tilted(degrees: f32, scale: f32, shift: (f32, f32)) -> [(f32, f32); 5] {
        let (sin, cos) = degrees.to_radians().sin_cos();
        let centre = (56.0, 72.0);
        DST_POINTS.map(|(x, y)| {
            let (dx, dy) = (x - centre.0, y - centre.1);
            (
                scale * (cos * dx - sin * dy) + shift.0,
                scale * (sin * dx + cos * dy) + shift.1,
            )
        })
    }

    /// Where the transform puts a point of the frame in the crop.
    fn applied(t: (f32, f32, f32, f32), p: (f32, f32)) -> (f32, f32) {
        let (scale, rotation, tx, ty) = t;
        let (sin, cos) = rotation.sin_cos();
        (
            scale * (cos * p.0 - sin * p.1) + tx,
            scale * (sin * p.0 + cos * p.1) + ty,
        )
    }

    /// Issue #54. The transform is meant to be a similarity: scale, shift
    /// and rotation. The rotation's sine was multiplied by zero, so a tilted
    /// face reached the embedder tilted, and shrunk by the cosine of the
    /// angle on top. Roll on the reference camera in an ordinary scan:
    /// -15 to +14 degrees.
    #[test]
    fn a_tilted_face_is_turned_upright() {
        for degrees in [-25.0, -10.0, 0.0, 10.0, 25.0] {
            let src = tilted(degrees, 1.7, (200.0, 90.0));
            let t = compute_similarity_transform(&src, &DST_POINTS);
            for (seen, want) in src.iter().zip(DST_POINTS.iter()) {
                let got = applied(t, *seen);
                assert!(
                    (got.0 - want.0).abs() < 0.05 && (got.1 - want.1).abs() < 0.05,
                    "at {degrees} degrees a landmark lands on {got:?}, not on {want:?}"
                );
            }
        }
    }

    /// The same on pixels: a bright spot where the tilted face's right eye
    /// is must come out where the template has the right eye.
    #[test]
    fn the_crop_of_a_tilted_face_has_its_eye_where_the_template_has_it() {
        let (w, h) = (640u32, 360u32);
        let src = tilted(20.0, 1.5, (300.0, 150.0));
        let mut frame = vec![10u8; (w * h) as usize];
        let (ex, ey) = (src[0].0.round() as i32, src[0].1.round() as i32);
        for dy in -2..=2 {
            for dx in -2..=2 {
                frame[((ey + dy) as u32 * w + (ex + dx) as u32) as usize] = 250;
            }
        }
        let landmarks = Landmarks {
            right_eye: src[0],
            left_eye: src[1],
            nose: src[2],
            right_mouth: src[3],
            left_mouth: src[4],
        };

        let crop = align_face(&frame, w, h, &landmarks);

        // Centre of the bright spot in the crop.
        let (mut sum_x, mut sum_y, mut n) = (0.0f32, 0.0f32, 0.0f32);
        for (i, _) in crop.iter().enumerate().filter(|(_, v)| **v == 250) {
            sum_x += (i % 112) as f32;
            sum_y += (i / 112) as f32;
            n += 1.0;
        }
        assert!(n > 0.0, "the eye is not in the crop at all");
        let (bx, by) = (sum_x / n, sum_y / n);
        assert!(
            (bx - DST_POINTS[0].0).abs() < 2.0 && (by - DST_POINTS[0].1).abs() < 2.0,
            "the eye is at ({bx:.1}, {by:.1}) in the crop, the template has it at {:?}",
            DST_POINTS[0]
        );
    }

    /// Landmarks that all coincide give nothing to fit; the transform must
    /// still be finite, and the crop black rather than garbage.
    #[test]
    fn coincident_landmarks_do_not_produce_nan() {
        let src = [(50.0, 50.0); 5];
        let (scale, rotation, tx, ty) = compute_similarity_transform(&src, &DST_POINTS);
        assert!(scale.is_finite() && rotation.is_finite() && tx.is_finite() && ty.is_finite());
    }

    #[test]
    fn align_produces_112x112() {
        let frame = vec![128u8; 640 * 360];
        let landmarks = Landmarks {
            right_eye: (320.0, 180.0),
            left_eye: (340.0, 180.0),
            nose: (330.0, 200.0),
            right_mouth: (320.0, 220.0),
            left_mouth: (340.0, 220.0),
        };
        let crop = align_face(&frame, 640, 360, &landmarks);
        assert_eq!(crop.len(), 112 * 112);
    }

    #[test]
    fn align_with_offset_landmarks() {
        let frame = vec![100u8; 320 * 240];
        let landmarks = Landmarks {
            right_eye: (140.0, 100.0),
            left_eye: (180.0, 100.0),
            nose: (160.0, 130.0),
            right_mouth: (145.0, 160.0),
            left_mouth: (175.0, 160.0),
        };
        let crop = align_face(&frame, 320, 240, &landmarks);
        assert_eq!(crop.len(), 112 * 112);
        let non_zero = crop.iter().filter(|&&p| p > 0).count();
        assert!(non_zero > 0, "crop should have non-zero pixels");
    }
}
