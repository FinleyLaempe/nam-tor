# FLIR — IR Face Liveness (learned PAD)

Shipped as the learned liveness veto since 0.5.0 (#82). It replaces the
self-trained `minifasnet_pad` ([learned-pad.md](learned-pad.md)), which was
trained on synthetic differentials only and rejected real faces on real
cameras (#77).

## Model Card

| Field | Value |
|---|---|
| Model id | `flir_liveness` |
| Publisher | Alibaba DAMO Academy, ModelScope `damo/cv_manual_face-liveness_flir` (alias `iic/…`) |
| Licence | MIT ([`packaging/licences/flir_liveness.LICENSE`](../../packaging/licences/flir_liveness.LICENSE)) |
| File | `flir_liveness.onnx` (upstream `model.onnx`, revision `2553744d`), 1,342,293 bytes |
| ONNX sha256 | `df80cea7228b92562692e56aac965d35766c77399159798c552fb3c77b410c72` |
| Input | `[1, 3, 112, 112]` f32: the face crop of the lit IR frame, grey repeated as three channels, `(v − 127.5) / 128` |
| Output | `[1, 2]` logits, class 0 = fake, class 1 = live |
| Role | Second-stage veto, after the analytic gates (`namtor-pad`) have passed the strobe differential |
| Thresholds | P(live) ≥ 0.9 live; ≤ 0.5 spoof; between undecided (refused, fail-closed) |

**Preprocessing** (`namtor_worker::learned_pad::face_crop`), taken from
ModelScope's own `FaceLivenessIrPipeline` source rather than the model card,
whose "96/112" is wrong: the detector's box padded by 16/112 of its size on
every side and clipped to the frame; made square by extending the shorter
side about its middle, clipped again; centred on a square of 127 grey;
scaled to 128 × 128 (bilinear) and cut to the middle 112 × 112. irlume's
evaluation script does the same.

**Thresholds.** One live pair in an attempt is enough to unlock, so a pair
counts as live only when the model is sure. The values come from the
model's published behaviour on 850 nm active-NIR faces (below), not from the
reference camera.

### Training Recipe

Not trained by Nam-tor and not reproducible here. The model card states:
SGD, 5 warm-up epochs, initial learning rate 1e-2, 20 epochs, on a private
dataset. Nam-tor ships the publisher's file unchanged; its hash is pinned in
`packaging/model-manifest.toml`.

### Dataset Description

Private to the publisher. The card names the target scenario: devices with
IR cameras that authenticate a person close to the camera (phones, access
control, attendance terminals, PCs), real faces against paper and screen
faces. Its composition, the cameras used and whether the people in it
consented cannot be inspected.

### Performance Metrics

None of these is a certification or a laboratory attack battery.

- **Publisher**, own evaluation set: 99.8 % of attacks rejected, 97.6 % of
  live faces passed.
- **irlume** (independent GPL-3.0 project, 2026-07 and 2026-08), per frame
  P(fake):
  - CBSR active-NIR 850 nm, 3,940 genuine faces of 197 people: median
    0.0000, 99th percentile 0.0085, max 0.86; 2 at or above 0.5, none at
    or above 0.9.
  - Tufts NIR stills (other wavelength, tight crops; off-domain): 40 % at
    or above 0.5.
  - Printed vinyl banner on two cameras: 122 of 123 frames at or above 0.9.
  - Phone and monitor screens: no face visible in IR at all, so the model
    is never reached.
- **Nam-tor reference camera** (Sonix IR, 640 × 360, 2026-12-07, production
  code path): the owner's live face, 24 frame pairs with a face, P(live)
  0.9936 at least. Alibaba's sample image of a 3D head bust: P(fake) 0.988
  (the synthetic model it replaces called it live, 0.99). Printed photos:
  not yet measured (#83).

### Limitations

- 3D heads and masks are caught only moderately (publisher).
- Strong light and direct sun change both pass and reject rates; a dim
  strobe phase raises P(fake) on genuine faces (irlume).
- Off-domain imagery (other wavelengths, transcoded stills) misfires.
- It judges the lit frame. The strobe differential, which removes ambient
  IR, is used only by the analytic gates.
- Measured on one camera of Nam-tor's own; the attack side on that camera
  is still open (#83).
