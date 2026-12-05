// SPDX-License-Identifier: GPL-3.0-only
//! Privacy scan: assert no wire type in `namtor_client::types` carries
//! biometric / matcher internals (embeddings, raw frames, match scores,
//! thresholds, templates, pixels).
//!
//! The scan serializes a representative sample of each public D-Bus type to
//! JSON and walks every field name recursively. If any forbidden substring
//! appears, the test fails and names the leaking field. This is the CI
//! enforcement of spec §9.2 ("no biometric data in the UI").
//!
//! Two types are outside the scan, and are the two exceptions to the rule it
//! enforces: [`PreviewFrame`] (issue #47), the small picture the person
//! enrolling is shown so that they can centre their face, and
//! [`RecognitionReport`] (issue #51), which tells an unlocked caller how
//! similar their own face was in a test they asked for. Both are pinned at
//! the end of this file instead of being let through the scan.

use namtor_client::{
    EnrollmentProgress, EnrollmentProgressV3, EnrollmentReviewV3, LivenessCheck,
    PamServiceCompatibility, PamServiceInfo, PreviewFrame, ProfileInfo, ProtectionKeyKind,
    ProtectionStatus, QualityLabel, RecognitionReport, RecognitionVerdict, ReviewOutcome,
    StatusReport,
};
use serde::Serialize;

/// Forbidden biometric field-name substrings. A field whose name contains any
/// of these (case-insensitive) would carry biometric material across the D-Bus
/// surface — a spec §9.2 violation.
///
/// Note: "frame" is intentionally absent — `frames_captured`, `frames_seen`,
/// `frames_accepted`, and `frames_rejected` are approved coarse counts, not
/// raw frame data. The forbidden targets are `raw_frame`, `pixel`, `image`,
/// `template`, `embedding`, `score`, `threshold`, `biometric`, `key`, `nonce`.
const FORBIDDEN: &[&str] = &[
    "raw_frame",
    "pixel",
    "image",
    "template",
    "embedding",
    "score",
    "threshold",
    "biometric",
    "key",
    "nonce",
    "vector",
];

/// Recursively walk a JSON value and collect field names that contain any
/// forbidden substring.
fn scan_value(value: &serde_json::Value, hits: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                let lower = key.to_lowercase();
                for forbidden in FORBIDDEN {
                    if lower.contains(forbidden) {
                        hits.push(key.clone());
                    }
                }
                scan_value(val, hits);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                scan_value(item, hits);
            }
        }
        _ => {}
    }
}

/// Serialize a sample of each type and scan its JSON field names for
/// forbidden biometric substrings.
fn forbidden_fields<T: Serialize>(sample: &T) -> Vec<String> {
    let json = serde_json::to_value(sample).expect("serialize sample");
    let mut hits = Vec::new();
    scan_value(&json, &mut hits);
    hits
}

#[test]
fn profile_info_carries_no_biometrics() {
    let sample = ProfileInfo {
        id: "id-1".into(),
        name: "Alice".into(),
        enabled: true,
        created: 1_700_000_000,
        last_used: 1_700_000_100,
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "ProfileInfo leaked fields: {hits:?}");
}

#[test]
fn enrollment_progress_carries_no_biometrics() {
    let sample = EnrollmentProgress {
        session_id: "sess-1".into(),
        frames_captured: 12,
        quality: QualityLabel::High,
        coverage_percent: 80,
    };
    let hits = forbidden_fields(&sample);
    assert!(
        hits.is_empty(),
        "EnrollmentProgress leaked fields: {hits:?} (note: 'frames_captured' is a coarse \
         count, not a frame — the forbidden list targets raw biometric field names)"
    );
}

#[test]
fn review_outcome_carries_no_biometrics() {
    let sample = ReviewOutcome {
        profile_id: "id-1".into(),
        needs_reenroll: false,
        quality: QualityLabel::High,
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "ReviewOutcome leaked fields: {hits:?}");
}

#[test]
fn status_report_carries_no_biometrics() {
    let sample = StatusReport {
        api_version: 2,
        profiles: vec![ProfileInfo {
            id: "id-1".into(),
            name: "Alice".into(),
            enabled: true,
            created: 1_700_000_000,
            last_used: 0,
        }],
        emitter_armed: false,
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "StatusReport leaked fields: {hits:?}");
}

#[test]
fn pam_service_info_carries_no_biometrics() {
    let sample = PamServiceInfo {
        id: "gdm-password".into(),
        display_name: "GDM Password".into(),
        enabled: true,
        compatibility: PamServiceCompatibility::Safe,
        description: "GNOME Display Manager".into(),
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "PamServiceInfo leaked fields: {hits:?}");
}

#[test]
fn protection_status_carries_no_biometrics() {
    let sample = ProtectionStatus {
        sealing: ProtectionKeyKind::Tpm2,
        has_tpm: true,
        warning: String::new(),
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "ProtectionStatus leaked fields: {hits:?}");
}

#[test]
fn enrollment_progress_v3_carries_no_biometrics() {
    let sample = EnrollmentProgressV3 {
        session: "sess-1".into(),
        phase: "capturing".into(),
        quality_percent: 80,
        diversity_percent: 70,
        frames_seen: 12,
        frames_accepted: 10,
        frames_rejected: 2,
        quality_bucket: 2,
        guidance: "looking_good".into(),
    };
    let hits = forbidden_fields(&sample);
    assert!(
        hits.is_empty(),
        "EnrollmentProgressV3 leaked fields: {hits:?} (note: 'frames_seen'/'frames_accepted'/'frames_rejected' are approved coarse counts, not raw frames)"
    );
}

#[test]
fn enrollment_review_v3_carries_no_biometrics() {
    let sample = EnrollmentReviewV3 {
        session: "sess-1".into(),
        ready_to_save: true,
        quality_percent: 85,
        diversity_percent: 75,
        frames_accepted: 10,
        guidance: "looking_good".into(),
    };
    let hits = forbidden_fields(&sample);
    assert!(
        hits.is_empty(),
        "EnrollmentReviewV3 leaked fields: {hits:?} (note: 'frames_accepted' is an approved coarse count)"
    );
}

/// Mutation test: a struct with forbidden field names IS flagged. This
/// guards against the scan becoming a no-op.
#[test]
fn scan_flags_a_known_bad_struct() {
    #[derive(Serialize)]
    struct KnownBad {
        name: String,
        embedding: Vec<f32>,
        raw_frame: Vec<u8>,
        match_score: f32,
    }
    let bad = KnownBad {
        name: "evil".into(),
        embedding: vec![0.0; 4],
        raw_frame: vec![0; 4],
        match_score: 0.99,
    };
    let hits = forbidden_fields(&bad);
    assert!(hits.contains(&"embedding".into()), "embedding flagged");
    assert!(hits.contains(&"raw_frame".into()), "raw_frame flagged");
    assert!(hits.contains(&"match_score".into()), "match_score flagged");
}

// ---------------------------------------------------------------------------
// The one exception: the enrollment preview (issue #47)
// ---------------------------------------------------------------------------
//
// `PreviewFrame` carries pixels, which is what `FORBIDDEN` exists to keep out
// of this crate's types. The owner decided that the person enrolling may see
// what the camera sees, on these terms: only the connection that started the
// session is answered; the picture is fetched, never broadcast; it is grey,
// at most 320 samples on a side, and held by the daemon only while the
// session captures; nothing of it is written to disk or to a log.
//
// The list above is not relaxed for it. Instead the type is kept out of
// everything the scan covers, and the two checks below hold it there.

/// `PreviewFrame` must not implement `Serialize`.
///
/// Every other type in this file derives it, which is how a field ends up in
/// a view model, a settings file or a JSON log line, and how the scan gets to
/// see it. A picture that cannot be serialized cannot be embedded in any of
/// them. If this stops compiling ("type annotations needed"), somebody has
/// derived `Serialize` for it: take the derive out again rather than this
/// check.
const _: fn() = || {
    trait AmbiguousIfSerialize<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfSerialize<()> for T {}
    struct IsSerialize;
    impl<T: ?Sized + Serialize> AmbiguousIfSerialize<IsSerialize> for T {}
    let _ = <PreviewFrame as AmbiguousIfSerialize<_>>::probe;
};

/// Nor may it print itself: `{:?}` of a frame is its size, so a frame that
/// ends up in a log line or a panic message takes no picture with it.
#[test]
fn a_preview_frame_does_not_print_its_picture() {
    let frame = PreviewFrame {
        width: 2,
        height: 2,
        pixels: vec![201, 202, 203, 204],
    };
    let printed = format!("{frame:?}");
    assert!(printed.contains("width: 2"), "{printed}");
    for sample in ["201", "202", "203", "204"] {
        assert!(!printed.contains(sample), "{printed}");
    }
}

// ---------------------------------------------------------------------------
// The other exception: the recognition test (issue #51)
// ---------------------------------------------------------------------------
//
// `RecognitionReport` carries a similarity and the line a login accepts from,
// which is what "score" and "threshold" in `FORBIDDEN` exist to keep out of
// this crate's types. The owner decided that somebody who has unlocked the
// manager may see how well recognition works for them, on these terms: the
// daemon answers an unlocked connection, about its own user, in a method
// reply; the numbers are whole percentages; of the liveness check only
// passed or failed is said; the test is no authentication and counts for
// nothing.
//
// The list above is not relaxed for it, and the fields are not named so as
// to slip past it. The type is kept out of everything the scan covers, and
// the two checks below hold it there.

/// `RecognitionReport` must not implement `Serialize`, for the reason
/// `PreviewFrame` must not: that is how a value ends up in a view model, a
/// settings file or a JSON log line. If this stops compiling ("type
/// annotations needed"), somebody has derived `Serialize` for it: take the
/// derive out again rather than this check.
const _: fn() = || {
    trait AmbiguousIfSerialize<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfSerialize<()> for T {}
    struct IsSerialize;
    impl<T: ?Sized + Serialize> AmbiguousIfSerialize<IsSerialize> for T {}
    let _ = <RecognitionReport as AmbiguousIfSerialize<_>>::probe;
};

/// Nor may it print its numbers: `{:?}` of a report is its verdict, so a
/// report that ends up in a log line or a panic message takes no similarity
/// with it.
#[test]
fn a_recognition_report_does_not_print_its_numbers() {
    let report = RecognitionReport {
        verdict: RecognitionVerdict::NoMatch,
        similarity_percent: 27,
        accept_from_percent: 36,
        liveness: LivenessCheck::Passed,
    };
    let printed = format!("{report:?}");
    assert!(printed.contains("NoMatch"), "{printed}");
    for number in ["27", "36"] {
        assert!(!printed.contains(number), "{printed}");
    }
}
