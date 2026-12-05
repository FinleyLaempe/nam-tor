# Analytic PAD calibration: status

**The analytic presentation-attack-detection gates are not calibrated.** No corpus of live faces or of attacks has been collected for them, and nothing in this repository is evidence that they stop a presentation attack.

An earlier revision of this file said the gates had been calibrated "against a baseline of 1000+ captures of human faces under controlled lighting conditions". No such calibration exists: there is no data set, no script and no result behind that sentence, and the code says the opposite of it. It is withdrawn.

## What the code does

- The daemon builds `PadConfig::default()` (`crates/namtor-pad`); nothing calls `VerifyEngine::with_pad_config`. The thresholds in force are the four literals in that default.
- `crates/namtor-pad/src/calibration.rs` describes itself as "structural + arithmetic scaffolding only. No real attack corpus has been collected". `radial.rs` marks its gate UNCALIBRATED.
- The measurements recorded in `radial.rs` were taken on the reference camera with face boxes of about 50×48 px. Those boxes were a decoding error (issue #44): a face at that distance is about three times as wide. With correct boxes the gates look at a different region, and those measurements no longer describe what they see.
- The learned model (`minifasnet_pad.onnx`) was trained on synthetic strobe differentials only (`ml/reports/learned-pad.md`: "APCER / BPCER on real attacks is unmeasured") and is given the whole differential frame, not a face crop.

## What is known to be wrong (issue #69, from reading and from synthetic images; not from an attack)

- The specular gate compares a statistic that is never below 1 with a limit of 0.30. It cannot fail.
- The gradient statistic runs from 0 to about 16, not 0 to 1 as documented; at its limit of 0.45 it separates "has any structure" from "is noise".
- The radial gate abstains on a target without outward falloff, by design, and the energy gate passes anything that reflects the emitter.
- Read together: a flat object that reflects infrared and shows structure would pass every analytic gate that decides. Whether that holds on the camera has not been tried.

## What would make this a calibration

Captured strobe pairs of live faces and of attacks (screen replay, prints, at least), through the released pipeline with correctly decoded face boxes; each gate's statistic recorded per pair (the daemon logs them at debug under `namtor_daemon::verify`, issue #49); thresholds chosen from those distributions; the resulting APCER/BPCER reported with their sample sizes. Until then gate G4 stays withheld, and the README's warning not to enable face authentication on security-sensitive PAM services stands.

See also `docs/evidence/status-audit.md` (PAD rows) and `ml/reports/analytic-pad-calibration.md`.
