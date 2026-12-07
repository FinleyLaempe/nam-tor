// SPDX-License-Identifier: GPL-3.0-only
//! Liveness measurement on a real camera (issues #49, #77).
//!
//! Two hardware-gated steps, run by hand:
//!
//! 1. `capture`: arms the emitter in short windows (each bounded by the
//!    device's watchdog, forced off on every exit path) and writes the raw
//!    8-bit frames to `NAMTOR_MEASURE_OUT`, named after `NAMTOR_MEASURE_LABEL`
//!    (`face`, `phone`, `print`, ...).
//! 2. `analyse`: reads every frame written there, pairs lit and unlit
//!    frames as the verify engine does, and prints per pair what the daemon
//!    would measure: detection, face share, the four analytic gates, and the
//!    learned model's live probability on the face crop the engine cuts from
//!    the lit frame (`learned_pad::face_crop`, #82). It ends with a summary
//!    per label.
//!
//! Frames of a face are biometric data. They stay in the directory the
//! caller names; nothing here sends or keeps them anywhere else.
//!
//! ```text
//! NAMTOR_HW_TEST=1 NAMTOR_MEASURE_OUT=/tmp/x NAMTOR_MEASURE_LABEL=face \
//!   cargo test -p namtor-daemon --test liveness_measure capture -- --ignored --nocapture
//! NAMTOR_MODELS_DIR=... NAMTOR_MEASURE_OUT=/tmp/x \
//!   cargo test -p namtor-daemon --test liveness_measure analyse -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use namtor_camera::watchdog::SystemClock;
use namtor_capture::frame::PixFmt;
use namtor_capture::ir_uvc::{IrUvc, ParityPolicy, V4l2IrStream};
use namtor_capture::source::{CaptureSource, SourceCaps, Spectrum};
use namtor_pad::{mean_u8, run_analytic_pad, strobe_difference, PadConfig};
use namtor_recog::RecognitionPipeline;
use namtor_worker::learned_pad::{
    face_crop, LearnedPadBackend, OnnxCpuLearnedPad, VetoPolicy, LEARNED_PAD_INPUT,
};

// Shared with enrollment_live.rs, which uses the parts this file does not.
#[allow(dead_code)]
mod hw_emitter;

const IR_NODE: &str = "/dev/video2";
const META_NODE: &str = "/dev/video3";
const IR_W: u32 = 640;
const IR_H: u32 = 360;
/// Longest one armed window lasts here, well inside the watchdog's budget.
const WINDOW: Duration = Duration::from_millis(1500);
/// Dark time between two windows.
const GAP: Duration = Duration::from_millis(800);

fn out_dir() -> Option<PathBuf> {
    std::env::var_os("NAMTOR_MEASURE_OUT").map(PathBuf::from)
}

fn quirks_dirs() -> Vec<PathBuf> {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    vec![
        repo.join("quirks/devices"),
        PathBuf::from("/usr/share/namtor/quirks/devices"),
    ]
}

#[test]
#[ignore = "requires the reference camera; run with NAMTOR_HW_TEST=1"]
fn capture() {
    if std::env::var("NAMTOR_HW_TEST").is_err() {
        eprintln!("NAMTOR_HW_TEST not set; skipping");
        return;
    }
    let Some(out) = out_dir() else {
        eprintln!("NAMTOR_MEASURE_OUT not set; skipping");
        return;
    };
    let label = std::env::var("NAMTOR_MEASURE_LABEL").unwrap_or_else(|_| "face".into());
    let windows: usize = std::env::var("NAMTOR_MEASURE_WINDOWS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3);
    std::fs::create_dir_all(&out).expect("create the output directory");

    let Some((_, cfg)) = hw_emitter::emitter_cfg(&quirks_dirs(), hw_emitter::REFERENCE_VID_PID)
    else {
        panic!("no quirks entry for the reference camera");
    };
    let streamer = V4l2IrStream::open(Path::new(IR_NODE), Some(Path::new(META_NODE)), IR_W, IR_H)
        .expect("open the IR node (is the daemon holding it?)");
    let caps = SourceCaps {
        spectrum: Spectrum::Ir,
        format: PixFmt::Grey8,
        width: IR_W,
        height: IR_H,
        fps: 30,
        has_metadata: true,
    };
    let mut source = IrUvc::new(streamer, ParityPolicy, caps);
    source.start().expect("start the IR stream");

    let clock = SystemClock;
    let mut written = 0usize;
    for window in 0..windows {
        let mut armed =
            hw_emitter::ArmedEmitter::arm(Path::new(IR_NODE), &cfg).expect("arm the emitter");
        let mut watchdog = hw_emitter::watchdog_for(&cfg, &clock);
        watchdog.arm();
        let started = Instant::now();
        let mut index = 0usize;
        while started.elapsed() < WINDOW {
            if watchdog.check_expired() {
                armed.force_off();
                eprintln!("watchdog fired in window {window}");
                break;
            }
            let frame = match source.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => {
                    armed.force_off();
                    panic!("next_frame: {e}");
                }
            };
            let name = format!("{label}_{window:02}_{index:03}.grey");
            std::fs::write(out.join(&name), &frame.data).expect("write a frame");
            index += 1;
            written += 1;
        }
        armed.force_off();
        drop(armed);
        eprintln!("window {window}: {index} frames");
        std::thread::sleep(GAP);
    }
    source.stop();
    eprintln!("{written} frames of '{label}' in {}", out.display());
}

/// One frame read back, with its label and place in its window.
struct Shot {
    label: String,
    window: String,
    index: usize,
    data: Vec<u8>,
}

fn read_shots(dir: &Path) -> Vec<Shot> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .expect("read the measurement directory")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".grey"))
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| {
            let stem = n.trim_end_matches(".grey");
            let mut parts = stem.rsplitn(3, '_');
            let index = parts.next()?.parse().ok()?;
            let window = parts.next()?.to_string();
            let label = parts.next()?.to_string();
            let data = std::fs::read(dir.join(&n)).ok()?;
            (data.len() == (IR_W * IR_H) as usize).then_some(Shot {
                label,
                window,
                index,
                data,
            })
        })
        .collect()
}

/// One label's pairs, then per pair with a face: analytic live, and the
/// learned model's live probability.
type Label = (String, usize, Vec<(bool, f32)>);

#[test]
#[ignore = "reads frames written by `capture`; run with NAMTOR_MEASURE_OUT and NAMTOR_MODELS_DIR"]
fn analyse() {
    let Some(dir) = out_dir() else {
        eprintln!("NAMTOR_MEASURE_OUT not set; skipping");
        return;
    };
    let models = PathBuf::from(
        std::env::var_os("NAMTOR_MODELS_DIR").expect("NAMTOR_MODELS_DIR names the models"),
    );
    let mut pipeline = RecognitionPipeline::new(
        &models.join("yunet_2023mar.onnx"),
        &models.join("sface_2021dec.onnx"),
        (640, 640),
    )
    .expect("load the recognition pipeline");
    let learned = OnnxCpuLearnedPad::load(&models.join("flir_liveness.onnx"))
        .expect("load the liveness model");
    let live_min = VetoPolicy::default().live_min;
    let cfg = PadConfig::default();

    let shots = read_shots(&dir);
    println!(
        "label  window pair  lit_mean dark_mean det   share  energy gradient specular radial    live  learned_live"
    );
    let mut summary: Vec<Label> = Vec::new();
    let mut i = 0;
    while i + 1 < shots.len() {
        let (a, b) = (&shots[i], &shots[i + 1]);
        if a.label != b.label || a.window != b.window {
            i += 1;
            continue;
        }
        let (on, off) = if mean_u8(&a.data) >= mean_u8(&b.data) {
            (a, b)
        } else {
            (b, a)
        };
        i += 2;
        if summary.last().map(|e| e.0 != a.label).unwrap_or(true) {
            summary.push((a.label.clone(), 0, Vec::new()));
        }
        if let Some(e) = summary.last_mut() {
            e.1 += 1;
        }
        let lit_mean = mean_u8(&on.data);
        let dark_mean = mean_u8(&off.data);
        let d = strobe_difference(&on.data, &off.data, IR_W, IR_H).expect("differential");
        let Some(result) = pipeline
            .process_frame(&on.data, IR_W, IR_H)
            .expect("pipeline")
        else {
            println!(
                "{:6} {:6} {:4} {lit_mean:8.1} {dark_mean:9.1} no face",
                a.label,
                a.window,
                a.index / 2
            );
            continue;
        };
        let fb = &result.detection.box_;
        let x0 = fb.x.floor().clamp(0.0, IR_W as f32) as u32;
        let y0 = fb.y.floor().clamp(0.0, IR_H as f32) as u32;
        let x1 = (fb.x + fb.w).ceil().clamp(0.0, IR_W as f32) as u32;
        let y1 = (fb.y + fb.h).ceil().clamp(0.0, IR_H as f32) as u32;
        let bbox = (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1));
        let share = (bbox.2 * bbox.3) as f32 / (IR_W * IR_H) as f32;
        let nose = Some(result.detection.landmarks.nose);
        let pad = run_analytic_pad(&d, IR_W, IR_H, lit_mean, Some(bbox), &cfg, nose)
            .expect("analytic pad");
        let crop = face_crop(&on.data, IR_W, IR_H, (fb.x, fb.y, fb.w, fb.h));
        let learned_live = learned
            .infer(&crop, LEARNED_PAD_INPUT, LEARNED_PAD_INPUT)
            .map(|r| r.live_probability)
            .unwrap_or(f32::NAN);
        if let Some(e) = summary.last_mut() {
            e.2.push((pad.live, learned_live));
        }
        let radial = if pad.radial.undecided {
            format!("{:.3}?", pad.radial.raw)
        } else {
            format!("{:.3}", pad.radial.raw)
        };
        println!(
            "{:6} {:6} {:4} {lit_mean:8.1} {dark_mean:9.1} {:.3} {share:.3}  {:6.3} {:8.3} {:8.3} {radial:9} {:5} {learned_live:12.4}",
            a.label,
            a.window,
            a.index / 2,
            fb.score,
            pad.energy.raw,
            pad.gradient.raw,
            pad.specular.raw,
            pad.live,
        );
    }

    println!();
    println!(
        "label    pairs faces analytic_live learned_live(>={live_min}) learned_live median    min"
    );
    for (label, pairs, rows) in &summary {
        let faces = rows.len();
        let analytic = rows.iter().filter(|r| r.0).count();
        let passed = rows.iter().filter(|r| r.0 && r.1 >= live_min).count();
        let mut live: Vec<f32> = rows.iter().map(|r| r.1).collect();
        live.sort_by(|a, b| a.total_cmp(b));
        let median = live.get(live.len() / 2).copied().unwrap_or(f32::NAN);
        let min = live.first().copied().unwrap_or(f32::NAN);
        println!("{label:8} {pairs:5} {faces:5} {analytic:13} {passed:22} {median:19.4} {min:6.4}");
    }
}
