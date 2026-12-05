// SPDX-License-Identifier: GPL-3.0-only
//! Privacy scan: assert no UI-facing struct carries biometric / matcher
//! internals (embeddings, frames, scores, thresholds, landmarks, raw data).
//!
//! The scan serializes a representative sample of each public D-Bus type to
//! JSON and walks every field name recursively. If any forbidden substring
//! appears, the test fails and names the leaking field. This is the CI
//! enforcement of spec §9.2 ("no biometric data in the UI").
//!
//! There is one exception to "no frames", by the owner's decision (issue
//! #47): while somebody is enrolling, the capture page shows them a small
//! picture of what the camera sees, because nobody can centre their face
//! from the word "centre". Nothing in this file is relaxed for it. The
//! exception is pinned at the end, under "The camera preview", to exactly
//! one type, the few source files that show it, and its strings.
//!
//! And one to "no scores", likewise by the owner's decision (issue #51): the
//! Profiles page can run a recognition test and say how similar the face
//! was. It is pinned after the preview, under "The recognition test", in the
//! same way: one type that cannot be serialized, three source files, and
//! strings that are all in the registry.

use namtor_ui::privacy::{forbidden_fields, FORBIDDEN_SUBSTRINGS};
use namtor_ui::{
    client::{PamServiceCompatibility, PamServiceInfo, ProtectionKeyKind, ProtectionStatus},
    EnrollmentProgress, EnrollmentProgressV3, EnrollmentReviewV3, ProfileInfo, QualityLabel,
    ReviewOutcome, StatusReport,
};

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

#[test]
fn enrollment_view_v3_carries_no_biometrics() {
    use namtor_ui::view_model::EnrollmentViewV3;
    let sample = EnrollmentViewV3 {
        phase: "capturing".into(),
        quality_percent: 80,
        diversity_percent: 70,
        frames_seen: 12,
        frames_accepted: 10,
        frames_rejected: 2,
        quality_bucket: 2,
        guidance: "Looking good — keep going".into(),
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "EnrollmentViewV3 leaked fields: {hits:?}");
}

#[test]
fn review_view_v3_carries_no_biometrics() {
    use namtor_ui::view_model::ReviewViewV3;
    let sample = ReviewViewV3 {
        ready_to_save: true,
        quality_percent: 85,
        diversity_percent: 75,
        frames_accepted: 10,
        guidance: "Looking good — keep going".into(),
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "ReviewViewV3 leaked fields: {hits:?}");
}

#[test]
fn enrollment_state_carries_no_biometrics() {
    use namtor_ui::view_model::EnrollmentState;
    let sample = EnrollmentState::Error("something went wrong".into());
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "EnrollmentState leaked fields: {hits:?}");
}

#[test]
fn presenter_model_carries_no_biometrics() {
    use namtor_ui::view_model::PresenterModel;
    let sample = PresenterModel::default();
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "PresenterModel leaked fields: {hits:?}");
}

#[test]
fn forbidden_substrings_list_is_nonempty() {
    assert!(
        !FORBIDDEN_SUBSTRINGS.is_empty(),
        "scan list must not be vacuous"
    );
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"embedding"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"threshold"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"score"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"template"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"biometric"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"key"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"nonce"));
    assert!(FORBIDDEN_SUBSTRINGS.contains(&"pixel"));
}

/// A negative control: a struct that *does* carry an embedding must be
/// flagged. This guards against the scan becoming a no-op.
#[test]
fn scan_flags_a_known_bad_struct() {
    use serde::Serialize;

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

/// Mutation test: for every forbidden substring, inject it as a field name
/// into a struct shaped like `ProtectionView` and `ReadinessView` and assert
/// the scan catches it. This proves that adding any forbidden field to the
/// view model types would fail the privacy scan.
#[test]
fn mutation_test_forbidden_fields_in_protection_view() {
    let clean = namtor_ui::view_model::ProtectionView {
        label: "TPM2 (hardware-bound)".into(),
        warning: String::new(),
        is_software_fallback: false,
        emitter_reduced: false,
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean ProtectionView must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "label": "TPM2 (hardware-bound)",
            "warning": "",
            "is_software_fallback": false,
            "emitter_reduced": false,
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged by the scan"
        );
    }
}

#[test]
fn mutation_test_forbidden_fields_in_readiness_view() {
    let clean = namtor_ui::view_model::ReadinessView {
        daemon: namtor_ui::view_model::ReadinessLevel::Ready,
        model: namtor_ui::view_model::ReadinessLevel::Ready,
        camera: namtor_ui::view_model::ReadinessLevel::Ready,
        has_enrolled_profiles: true,
        enabled_pam_count: 2,
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean ReadinessView must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "daemon": "ready",
            "model": "ready",
            "camera": "ready",
            "has_enrolled_profiles": true,
            "enabled_pam_count": 2,
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged by the scan"
        );
    }
}

#[test]
fn mutation_test_forbidden_fields_in_enrollment_view_v3() {
    let clean = namtor_ui::view_model::EnrollmentViewV3 {
        phase: "capturing".into(),
        quality_percent: 80,
        diversity_percent: 70,
        frames_seen: 12,
        frames_accepted: 10,
        frames_rejected: 2,
        quality_bucket: 2,
        guidance: "Looking good".into(),
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean EnrollmentViewV3 must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "phase": "capturing",
            "quality_percent": 80,
            "diversity_percent": 70,
            "frames_seen": 12,
            "frames_accepted": 10,
            "frames_rejected": 2,
            "quality_bucket": 2,
            "guidance": "Looking good",
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged by the scan"
        );
    }
}

#[test]
fn mutation_test_forbidden_fields_in_review_view_v3() {
    let clean = namtor_ui::view_model::ReviewViewV3 {
        ready_to_save: true,
        quality_percent: 85,
        diversity_percent: 75,
        frames_accepted: 10,
        guidance: "Looking good".into(),
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean ReviewViewV3 must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "ready_to_save": true,
            "quality_percent": 85,
            "diversity_percent": 75,
            "frames_accepted": 10,
            "guidance": "Looking good",
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged by the scan"
        );
    }
}

/// The full `PresenterModel` (with all nested views populated) must pass the
/// privacy scan. This is the integration-level assertion that the complete
/// view model — including the new readiness and protection fields — carries
/// no biometric internals.
#[test]
fn populated_presenter_model_carries_no_biometrics() {
    use namtor_ui::view_model::{
        AuthenticationView, EnrollmentState, EnrollmentView, EnrollmentViewV3, ErrorView,
        PendingMerge, PendingPamToggle, PendingReplace, PresenterModel, ProtectionView,
        QualityView, ReadinessLevel, ReadinessView, ReviewView, ReviewViewV3, SystemView,
    };

    let model = PresenterModel {
        profiles: vec![namtor_ui::view_model::ProfileRowView {
            id: "id-1".into(),
            name: "Alice".into(),
            enabled: true,
            created: 1_700_000_000,
            last_used: 0,
        }],
        status: Some(namtor_ui::StatusReport {
            api_version: 2,
            profiles: vec![],
            emitter_armed: false,
        }),
        protection: Some(ProtectionView {
            label: "TPM2 (hardware-bound)".into(),
            warning: String::new(),
            is_software_fallback: false,
            emitter_reduced: false,
        }),
        readiness: Some(ReadinessView {
            daemon: ReadinessLevel::Ready,
            model: ReadinessLevel::Ready,
            camera: ReadinessLevel::Ready,
            has_enrolled_profiles: true,
            enabled_pam_count: 1,
        }),
        authentication: Some(AuthenticationView::default()),
        system: Some(SystemView::default()),
        pam_services: vec![],
        enrollment: Some(EnrollmentView {
            session_id: "sess-1".into(),
            frames_captured: 10,
            quality: QualityView {
                label: "high".into(),
                show_guidance: false,
            },
            coverage_percent: 80,
        }),
        review: Some(ReviewView {
            profile_id: "id-1".into(),
            needs_reenroll: false,
            quality_label: "high".into(),
            coverage_percent: 80,
            frames_captured: 10,
        }),
        pending_merge: Some(PendingMerge {
            src_id: "id-a".into(),
            src_name: "A".into(),
            dst_id: "id-b".into(),
            dst_name: "B".into(),
        }),
        pending_replace: Some(PendingReplace {
            id: "id-1".into(),
            old_name: "Old".into(),
            new_name: "New".into(),
        }),
        pending_pam_toggle: Some(PendingPamToggle {
            id: "sddm".into(),
            display_name: "SDDM".into(),
            enabled: true,
            high_impact: true,
        }),
        enrollment_state: EnrollmentState::Capturing,
        enrollment_session_v3: Some("sess-v3-1".into()),
        enrollment_view_v3: Some(EnrollmentViewV3 {
            phase: "capturing".into(),
            quality_percent: 80,
            diversity_percent: 70,
            frames_seen: 12,
            frames_accepted: 10,
            frames_rejected: 2,
            quality_bucket: 2,
            guidance: "Looking good — keep going".into(),
        }),
        review_view_v3: Some(ReviewViewV3 {
            ready_to_save: true,
            quality_percent: 85,
            diversity_percent: 75,
            frames_accepted: 10,
            guidance: "Looking good — keep going".into(),
        }),
        scan_pause: Some(namtor_ui::view_model::ScanPause::Unwatched),
        error: Some(ErrorView {
            title: "Test".into(),
            detail: "detail".into(),
            recovery: None,
        }),
        message: Some("ok".into()),
        is_loading: false,
        emitter_armed_warning: false,
    };
    let hits = forbidden_fields(&model);
    assert!(hits.is_empty(), "populated PresenterModel leaked: {hits:?}");
}

// ===========================================================================
// Task 13: accessibility / privacy scan coverage for new view types and
// user-facing strings. The tests below assert no biometric / internal
// wording leaks into UI strings and that the new view types
// (AuthenticationView, SystemView, ProfileSetupView) are scanned.
// ===========================================================================

use namtor_ui::privacy::forbidden_words_in_ui_string;
use namtor_ui::view_model::{AuthenticationView, ProfileSetupView};

/// `AuthenticationView` carries no biometric field names.
#[test]
fn authentication_view_carries_no_biometrics() {
    let sample = AuthenticationView {
        recommended_service: Some(namtor_ui::view_model::PamServiceRowView {
            id: "gdm-password".into(),
            display_name: "GDM Password".into(),
            enabled: false,
            compatibility: PamServiceCompatibility::Safe,
            description: "GNOME Display Manager".into(),
        }),
        safe_services: vec![],
        risky_services: vec![],
        unsupported_services: vec![],
    };
    let hits = forbidden_fields(&sample);
    assert!(
        hits.is_empty(),
        "AuthenticationView leaked fields: {hits:?}"
    );
}

/// `SystemView` carries no biometric field names.
#[test]
fn system_view_carries_no_biometrics() {
    use namtor_ui::view_model::{ProtectionView, SystemView};
    let sample = SystemView {
        daemon_running: true,
        camera: namtor_ui::CameraPresence::Present,
        models_loaded: true,
        protection: ProtectionView {
            label: "TPM2 (hardware-bound)".into(),
            warning: String::new(),
            is_software_fallback: false,
            emitter_reduced: false,
        },
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "SystemView leaked fields: {hits:?}");
}

/// `ProfileSetupView` carries no biometric field names.
#[test]
fn profile_setup_view_carries_no_biometrics() {
    let sample = ProfileSetupView {
        name_placeholder: "e.g. Home Office".into(),
        privacy_acknowledged: false,
    };
    let hits = forbidden_fields(&sample);
    assert!(hits.is_empty(), "ProfileSetupView leaked fields: {hits:?}");
}

/// Mutation test: every forbidden substring injected into a
/// `ProfileSetupView`-shaped JSON object is caught by the scan. This proves
/// adding any forbidden field to the new setup view would fail CI.
#[test]
fn mutation_test_forbidden_fields_in_profile_setup_view() {
    let clean = ProfileSetupView {
        name_placeholder: "e.g. Home Office".into(),
        privacy_acknowledged: false,
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean ProfileSetupView must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "name_placeholder": "e.g. Home Office",
            "privacy_acknowledged": false,
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged in ProfileSetupView"
        );
    }
}

/// Mutation test: every forbidden substring injected into a `SystemView`-
/// shaped JSON object is caught by the scan.
#[test]
fn mutation_test_forbidden_fields_in_system_view() {
    use namtor_ui::view_model::{ProtectionView, SystemView};
    let clean = SystemView {
        daemon_running: true,
        camera: namtor_ui::CameraPresence::Present,
        models_loaded: true,
        protection: ProtectionView::default(),
    };
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean SystemView must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "daemon_running": true,
            "camera": "present",
            "models_loaded": true,
            "protection": {
                "label": "TPM2 (hardware-bound)",
                "warning": "",
                "is_software_fallback": false,
                "emitter_reduced": false
            },
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged in SystemView"
        );
    }
}

/// Mutation test: every forbidden substring injected into an
/// `AuthenticationView`-shaped JSON object is caught by the scan.
#[test]
fn mutation_test_forbidden_fields_in_authentication_view() {
    let clean = AuthenticationView::default();
    assert!(
        forbidden_fields(&clean).is_empty(),
        "clean AuthenticationView must pass scan"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let key = (*forbidden).to_string();
        let json = serde_json::json!({
            "recommended_service": null,
            "safe_services": [],
            "risky_services": [],
            "unsupported_services": [],
            key: "injected",
        });
        let mut hits = Vec::new();
        namtor_ui::privacy::scan_value(&json, &mut hits);
        assert!(
            hits.iter()
                .any(|h: &String| h.to_lowercase().contains(forbidden)),
            "forbidden field '{forbidden}' was NOT flagged in AuthenticationView"
        );
    }
}

/// Registry of every user-facing string literal in the UI source.
/// Each entry is `(source_file, string)`. The biometric-wording scan and
/// mutation tests operate on this registry. Keeping it in the test file
/// makes the scan deterministic and CI-safe (no GTK init needed).
const UI_STRING_REGISTRY: &[(&str, &str)] = &[
    // scan_feedback.rs — the shared scan widgets extracted during the GTK4
    // consolidation. These were absent from the registry entirely, so the
    // privacy scan never checked the guidance text the enrollment screen
    // actually shows. Caught by ui_string_registry_covers_all_ui_sources
    // once it started deriving its expectations from the source tree.
    ("scan_feedback.rs", "Every signal is good enough right now"),
    ("scan_feedback.rs", "Face position indicator"),
    ("scan_feedback.rs", "Needs attention"),
    ("scan_feedback.rs", "Nothing"),
    ("scan_feedback.rs", "Scan guidance"),
    ("scan_feedback.rs", "Signal needing attention"),
    ("scan_feedback.rs", "Views kept"),
    ("scan_feedback.rs", "Waiting for the first view"),
    ("scan_feedback.rs", "What the scan is waiting on"),
    ("scan_feedback.rs", "What to do right now to improve the scan"),
    ("scan_feedback.rs", "—"),
    (
        "scan_feedback.rs",
        "A silhouette whose color shows how usable the camera's view is",
    ),
    // preview.rs — the camera preview on the capture page (issue #47).
    ("preview.rs", "Camera preview"),
    (
        "preview.rs",
        "What the camera sees, mirrored, so you can center your face",
    ),
    (
        "preview.rs",
        "This preview is only shown here, while you scan. It is not stored.",
    ),
    // recognition_test.rs — "Test recognition" on the Profiles page (issue
    // #51). Every string the file passes to tr()/tr_args(), which
    // `the_registry_lists_every_string_of_the_recognition_test` enforces.
    ("recognition_test.rs", "Test recognition"),
    (
        "recognition_test.rs",
        "Check that your face is recognised before you rely on it. The test unlocks nothing and is not counted as a login attempt.",
    ),
    ("recognition_test.rs", "Test recognition group"),
    (
        "recognition_test.rs",
        "Scan your face once and compare it with your profiles",
    ),
    ("recognition_test.rs", "_Test"),
    ("recognition_test.rs", "Scan your face once"),
    (
        "recognition_test.rs",
        "Look at the camera as you do to log in.",
    ),
    ("recognition_test.rs", "Looking for your face…"),
    (
        "recognition_test.rs",
        "Keep looking at the camera. This takes a few seconds.",
    ),
    ("recognition_test.rs", "Recognised"),
    ("recognition_test.rs", "Not recognised"),
    (
        "recognition_test.rs",
        "The liveness check failed, so the face was not compared.",
    ),
    (
        "recognition_test.rs",
        "The face could not be compared. Try again.",
    ),
    ("recognition_test.rs", "No face found"),
    (
        "recognition_test.rs",
        "Look straight at the camera from an arm's length and try again.",
    ),
    ("recognition_test.rs", "No profile to compare with"),
    ("recognition_test.rs", "Enroll a face first."),
    (
        "recognition_test.rs",
        "Similarity {} % (accepted from {} %)",
    ),
    ("recognition_test.rs", "Liveness check passed"),
    ("recognition_test.rs", "Camera is busy"),
    (
        "recognition_test.rs",
        "An enrollment, a login or another program is using the camera. Try again in a moment.",
    ),
    ("recognition_test.rs", "The test was not run"),
    (
        "recognition_test.rs",
        "The Nam-tor daemon was restarted and no longer knows this window. Unlock again and repeat the test.",
    ),
    ("recognition_test.rs", "The test did not finish"),
    (
        "recognition_test.rs",
        "The Nam-tor daemon did not answer in the time a test takes. The camera may have stopped delivering pictures. Try again; if it happens again, restart the daemon.",
    ),
    (
        "recognition_test.rs",
        "The Nam-tor daemon refused it for this user.",
    ),
    (
        "recognition_test.rs",
        "The running Nam-tor daemon is older than these settings. Restart it and try again.",
    ),
    (
        "recognition_test.rs",
        "The Nam-tor daemon did not answer.",
    ),
    ("recognition_test.rs", "The test could not be completed"),
    ("recognition_test.rs", "The Nam-tor daemon said: {}"),
    ("shell.rs", "Nam-tor"),
    ("shell.rs", "Nam-tor settings"),
    ("shell.rs", "Loading…"),
    ("shell.rs", "Loading Nam-tor settings"),
    ("shell.rs", "Cannot reach the Nam-tor daemon"),
    ("shell.rs", "Nam-tor daemon unreachable"),
    ("shell.rs", "Retry"),
    ("shell.rs", "Retry connection"),
    ("shell.rs", "Try reconnecting to the Nam-tor daemon"),
    ("shell.rs", "Profiles"),
    ("shell.rs", "Authentication"),
    ("shell.rs", "System"),
    // shell.rs — the pages that stand in for the app while the daemon is
    // being reached, or when it cannot be used (issues #45, #58, #60). Every
    // string the file passes to tr()/tr_args(), which
    // `the_registry_lists_every_string_of_the_shell` enforces.
    ("shell.rs", "_Retry"),
    ("shell.rs", "_Unlock"),
    ("shell.rs", "Unlock"),
    ("shell.rs", "Authenticate as an administrator"),
    ("shell.rs", "_Try Again"),
    ("shell.rs", "Try unlocking again"),
    ("shell.rs", "Ask for the administrator password again"),
    (
        "shell.rs",
        "Face authentication is managed by an administrator. Unlock once and this window stays unlocked until you close it.",
    ),
    (
        "shell.rs",
        "From a terminal, sudo works without unlocking: sudo namtor-cli …",
    ),
    ("shell.rs", "Connecting…"),
    (
        "shell.rs",
        "The settings are contacting the Nam-tor daemon.",
    ),
    ("shell.rs", "Connecting to the Nam-tor daemon"),
    ("shell.rs", "It is started now if it was not running."),
    ("shell.rs", "Waiting for authentication…"),
    ("shell.rs", "Waiting for the password dialog"),
    (
        "shell.rs",
        "Enter an administrator password in the dialog that has opened. It may be behind this window.",
    ),
    (
        "shell.rs",
        "The settings app cannot communicate with the system daemon.",
    ),
    ("shell.rs", "Locked"),
    ("shell.rs", "Administrator authentication required"),
    (
        "shell.rs",
        "Nothing was changed. Unlock to enter an administrator password.",
    ),
    ("shell.rs", "This window is locked again"),
    (
        "shell.rs",
        "The Nam-tor daemon was restarted and no longer knows this window. Nothing was changed. Unlock again, then repeat what you were doing.",
    ),
    (
        "shell.rs",
        "A polkit authentication agent has to be running in your session. Most desktops start one; a session without a desktop may not.",
    ),
    (
        "shell.rs",
        "No authentication agent is running in this session",
    ),
    (
        "shell.rs",
        "The authorization service (polkit) could not be asked",
    ),
    (
        "shell.rs",
        "Check that polkit is installed and running: systemctl status polkit",
    ),
    (
        "shell.rs",
        "The password dialog was not answered in time",
    ),
    (
        "shell.rs",
        "Try again and answer the password dialog. It may open behind this window.",
    ),
    ("shell.rs", "The Nam-tor daemon said: {}"),
    ("shell.rs", "No password dialog could be shown"),
    (
        "shell.rs",
        "These settings stay locked until an administrator has authenticated, and nothing could ask for the password.",
    ),
    ("shell.rs", "Nothing was changed."),
    ("shell.rs", "A password request is already waiting"),
    (
        "shell.rs",
        "A password dialog for Nam-tor has not been answered yet. Find it and answer or close it, then try again.",
    ),
    ("shell.rs", "Technical detail: {}"),
    (
        "shell.rs",
        "Settings and the daemon are different versions",
    ),
    (
        "shell.rs",
        "The Nam-tor daemon that is running does not match these settings.",
    ),
    ("shell.rs", "The daemon has to be restarted"),
    (
        "shell.rs",
        "The namtor packages were updated without restarting the daemon.",
    ),
    (
        "shell.rs",
        "Restart it: sudo systemctl restart namtor-daemon",
    ),
    (
        "shell.rs",
        "If that does not help, the two packages are from different releases: reinstall namtor and namtor-ui together",
    ),
    ("shell.rs", "Please wait while the daemon is contacted."),
    ("shell.rs", "{}. {}"),
    // enrollment.rs — the stopped page of a scan the daemon paused (issue
    // #57), and going on with a scan from there.
    ("enrollment.rs", "The scan was paused"),
    (
        "enrollment.rs",
        "The camera was switched off because this window stopped following the scan for a few seconds. Nothing is lost: resume the scan, or review what it has collected.",
    ),
    ("enrollment.rs", "Resume _Scan"),
    ("enrollment.rs", "Resume scan"),
    (
        "enrollment.rs",
        "Switch the camera back on and go on scanning",
    ),
    ("enrollment.rs", "Add New Profile"),
    ("enrollment.rs", "Profile Name"),
    ("enrollment.rs", "Profile name"),
    ("enrollment.rs", "Enter a descriptive name for this profile"),
    ("enrollment.rs", "e.g. Home Office"),
    (
        "enrollment.rs",
        "Your face model is encrypted and stored locally on this device. No face data leaves the system.",
    ),
    ("enrollment.rs", "Start Enrollment"),
    ("enrollment.rs", "Start enrollment"),
    ("enrollment.rs", "Begin the face enrollment capture process"),
    ("enrollment.rs", "Cancel"),
    ("enrollment.rs", "Cancel enrollment"),
    ("enrollment.rs", "Discard the new profile and return to the list"),
    ("enrollment.rs", "Cancel profile creation"),
    ("enrollment.rs", "Quality:"),
    ("enrollment.rs", "Capture quality percentage"),
    ("enrollment.rs", "Diversity:"),
    ("enrollment.rs", "Pose diversity percentage"),
    ("enrollment.rs", "Accepted:"),
    ("enrollment.rs", "Frames accepted and seen counts"),
    ("enrollment.rs", "Live capture guidance"),
    ("enrollment.rs", "Enrollment diversity progress"),
    ("enrollment.rs", "Stop"),
    ("enrollment.rs", "Stop capture"),
    ("enrollment.rs", "Stop capturing and review the enrolled profile"),
    ("enrollment.rs", "Cancel enrollment"),
    ("enrollment.rs", "Discard the enrollment and return to the profile list"),
    ("enrollment.rs", "Cancel enrollment and discard frames"),
    ("review.rs", "Review Enrollment"),
    ("review.rs", "Quality:"),
    ("review.rs", "Capture quality percentage"),
    ("review.rs", "Diversity:"),
    ("review.rs", "Pose diversity percentage"),
    ("review.rs", "Frames accepted:"),
    ("review.rs", "Number of accepted frames"),
    ("review.rs", "Enrollment guidance"),
    ("review.rs", "Save Profile"),
    ("review.rs", "Save profile"),
    ("review.rs", "Commit the captured profile to storage"),
    ("review.rs", "Resume Capture"),
    ("review.rs", "Resume capture"),
    ("review.rs", "Return to capturing to add more frames"),
    ("review.rs", "Discard"),
    ("review.rs", "Discard profile"),
    ("review.rs", "Throw away the captured profile without saving"),
    ("profile_list.rs", "Reduced protection: Always-on emitter detected"),
    ("profile_list.rs", "Reduced emitter protection warning"),
    ("profile_list.rs", "No profiles enrolled yet."),
    ("profile_list.rs", "Empty profile list"),
    ("profile_list.rs", "Enrolled profile row"),
    ("profile_list.rs", "Enabled"),
    ("profile_list.rs", "Enable profile"),
    ("profile_list.rs", "Toggle profile"),
    ("profile_list.rs", "on or off"),
    ("profile_list.rs", "last used:"),
    ("profile_list.rs", "never"),
    ("profile_list.rs", "Timestamp of last successful authentication"),
    ("system_status.rs", "System status unavailable."),
    ("system_status.rs", "System status unavailable"),
    ("system_status.rs", "System status"),
    ("system_status.rs", "Nam-tor Daemon"),
    ("system_status.rs", "Whether the Nam-tor daemon process is running"),
    ("system_status.rs", "Running"),
    ("system_status.rs", "Stopped"),
    ("system_status.rs", "IR Camera"),
    ("system_status.rs", "Whether an infrared camera was detected"),
    ("system_status.rs", "Detected"),
    ("system_status.rs", "Not detected"),
    ("system_status.rs", "Inference Models"),
    ("system_status.rs", "Whether the inference models are loaded"),
    ("system_status.rs", "Loaded"),
    ("system_status.rs", "Missing"),
    ("system_status.rs", "Software (fallback)"),
    ("system_status.rs", "TPM2 Hardware-bound"),
    ("system_status.rs", "Storage Protection"),
    (
        "system_status.rs",
        "How the enrolled face profiles are protected at rest",
    ),
    ("system_status.rs", "Storage protection warning"),
    ("system_status.rs", "Troubleshooting"),
    ("system_status.rs", "Restart Daemon"),
    ("system_status.rs", "Restart the Nam-tor daemon"),
    ("system_status.rs", "Restart the system daemon service"),
    ("system_status.rs", "View System Logs"),
    ("system_status.rs", "View Nam-tor system logs"),
    ("system_status.rs", "Open the system journal for the Nam-tor daemon"),
    ("pam_services.rs", "Authentication uses"),
    ("pam_services.rs", "No PAM services found."),
    ("pam_services.rs", "Empty PAM service list"),
    ("pam_services.rs", "Compatibility:"),
    ("pam_services.rs", "Service compatibility:"),
    ("pam_services.rs", "Toggle"),
    ("pam_services.rs", "Enable"),
    ("pam_services.rs", "authentication"),
    ("pam_services.rs", "Toggle whether"),
    ("pam_services.rs", "uses face authentication"),
    ("pam_services.rs", "is incompatible and cannot be enabled."),
    ("recovery.rs", "Recovery Steps:"),
    ("recovery.rs", "Detailed explanation of the recovery state"),
    ("recovery.rs", "Recovery guidance steps"),
];

/// Test 7: no user-facing UI string in the registry contains a forbidden
/// biometric / internal term.
#[test]
fn no_biometric_wording_in_ui_strings() {
    let mut leaks = Vec::new();
    for (file, s) in UI_STRING_REGISTRY {
        let hits = forbidden_words_in_ui_string(s);
        if !hits.is_empty() {
            leaks.push(format!("{file}: {s:?} -> {hits:?}"));
        }
    }
    assert!(
        leaks.is_empty(),
        "forbidden biometric/internal wording in UI strings:\n{}",
        leaks.join("\n")
    );
}

/// Test 8: the privacy scan covers the new view types
/// (AuthenticationView, SystemView, ProfileSetupView) — each has a dedicated
/// scan test above, and each is exercised by the populated model test.
#[test]
fn privacy_scan_covers_new_view_types() {
    use namtor_ui::view_model::{
        AuthenticationView, PendingPamToggle, PresenterModel, ProfileSetupView, SystemView,
    };

    let model = PresenterModel {
        authentication: Some(AuthenticationView::default()),
        system: Some(SystemView::default()),
        ..Default::default()
    };
    assert!(forbidden_fields(&model).is_empty());

    let setup = ProfileSetupView {
        name_placeholder: "e.g. Home".into(),
        privacy_acknowledged: true,
    };
    assert!(forbidden_fields(&setup).is_empty());

    // All three new view types must be reachable from the public API.
    let _auth = AuthenticationView::default();
    let _sys = SystemView::default();
    let _setup = ProfileSetupView::default();
    let _toggle = PendingPamToggle {
        id: "x".into(),
        display_name: "X".into(),
        enabled: false,
        high_impact: false,
    };
}

/// Test 10 (mutation): inject a forbidden word into a copy of a registry
/// string and verify the scan catches it. This proves the
/// `no_biometric_wording_in_ui_strings` test is not vacuous — if a
/// contributor adds a forbidden term to any UI string, the test fails.
#[test]
fn mutation_forbidden_word_rejected() {
    let baseline = "Save the enrolled profile";
    assert!(
        forbidden_words_in_ui_string(baseline).is_empty(),
        "baseline must be clean"
    );

    for forbidden in FORBIDDEN_SUBSTRINGS {
        let poisoned = format!("{baseline} ({forbidden} leaked)");
        let hits = forbidden_words_in_ui_string(&poisoned);
        assert!(
            hits.contains(forbidden),
            "forbidden word '{forbidden}' was NOT caught in UI string"
        );
    }
}

/// The UI string registry is non-empty and covers every UI source file
/// that renders user-facing text.
#[test]
fn ui_string_registry_covers_all_ui_sources() {
    assert!(
        !UI_STRING_REGISTRY.is_empty(),
        "registry must not be vacuous"
    );
    let files: std::collections::BTreeSet<&str> =
        UI_STRING_REGISTRY.iter().map(|(f, _)| *f).collect();

    // Derive the expected set from the source tree, not from a literal list.
    //
    // The list was hardcoded, so it could only ever check that the registry
    // still mentioned files someone had thought of once. It required
    // "navigation.rs" — deleted in 196d4a4 when the two divergent enrollment
    // UIs were consolidated — so the registry kept 31 strings belonging to
    // code that no longer ships, and this test passed while asserting
    // coverage of a file that does not exist. It equally could not notice a
    // NEW component landing with no registry entries, which is the only
    // regression it exists to catch.
    let components = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/components");
    let mut expected: Vec<String> = std::fs::read_dir(&components)
        .expect("read src/components")
        .filter_map(|e| {
            let name = e.ok()?.file_name().to_string_lossy().into_owned();
            // mod.rs only re-exports; it holds no user-facing strings.
            (name.ends_with(".rs") && name != "mod.rs").then_some(name)
        })
        .collect();
    expected.push("shell.rs".to_string());
    expected.sort();

    let missing: Vec<&String> = expected
        .iter()
        .filter(|f| !files.contains(f.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "UI sources with no strings in the registry: {missing:?}\n\
         Add their user-facing strings so the privacy scan covers them."
    );

    // And the converse: a registry key naming a file that no longer exists
    // means the scan is guarding deleted code.
    let stale: Vec<&&str> = files
        .iter()
        .filter(|f| !expected.iter().any(|e| e == *f))
        .collect();
    assert!(
        stale.is_empty(),
        "registry names UI sources that no longer exist: {stale:?}"
    );
}

// ===========================================================================
// The camera preview (issue #47): the one exception, and its limits
// ===========================================================================
//
// What the owner agreed to, and what the daemon enforces: the picture goes to
// the connection that started the enrollment session and to nobody else; it
// is fetched by a method call, never broadcast; it is 8-bit grey, at most 320
// samples on a side, held by the daemon only while the session captures and
// zeroized after; nothing of it is written to disk or to a log.
//
// On this side of the bus that leaves three things to hold, and one test for
// each: the picture stays out of everything the scan above covers, it is
// handled in a known handful of source files and no others, and the page
// that shows it says what becomes of it (the strings are in the registry
// above, and `camera_preview.rs` checks the page says them).

/// The picture goes from the D-Bus reply to the widget. It must never become
/// part of the view model, which is cloned on every render, compared, and
/// serializable. A scan in full flight, preview and all, leaves a model the
/// scan above has nothing to say about.
#[test]
fn the_camera_preview_never_enters_the_view_model() {
    use namtor_ui::fake::FakeManagerClient;
    use namtor_ui::ProfilePresenter;

    let mut presenter = ProfilePresenter::new(FakeManagerClient::new(), 1000);
    presenter.start_enrollment_v3("Alice");
    presenter.poll_progress_v3();
    let frame = presenter
        .preview_frame_v3()
        .expect("the fake has a preview for a capturing session");
    assert!(!frame.pixels.is_empty(), "there is a picture to keep out");

    let model = presenter.model();
    let hits = forbidden_fields(model);
    assert!(hits.is_empty(), "the model leaked: {hits:?}");

    // And not under some other name either: nothing in the model is a run of
    // numbers as long as the picture.
    fn longest_number_run(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Array(items) => {
                let own = if items.iter().all(serde_json::Value::is_number) {
                    items.len()
                } else {
                    0
                };
                items.iter().map(longest_number_run).fold(own, usize::max)
            }
            serde_json::Value::Object(map) => {
                map.values().map(longest_number_run).max().unwrap_or(0)
            }
            _ => 0,
        }
    }
    let json = serde_json::to_value(model).expect("the model serializes");
    assert!(
        longest_number_run(&json) < frame.pixels.len(),
        "the model carries an array the size of the preview: {json}"
    );
}

/// The source files that may handle a picture, and what each does with it.
/// Anything else under `src/` that names one of [`PICTURE_TOKENS`] fails
/// `only_the_preview_handles_a_picture`.
const PICTURE_SOURCES: &[(&str, &str)] = &[
    (
        "components/preview.rs",
        "turns a frame into a texture on the picture",
    ),
    (
        "components/enrollment.rs",
        "puts the preview on the capture page and takes it off",
    ),
    (
        "presenter.rs",
        "fetches the frame for the session it is capturing",
    ),
    ("app.rs", "the refresh timer: presenter to picture"),
    ("client.rs", "re-exports the type"),
];

/// What handling a picture looks like in this crate's source.
const PICTURE_TOKENS: &[&str] = &[
    // The type the picture arrives in, and the calls that pass it on.
    "PreviewFrame",
    "preview_frame",
    "show_preview",
    // The GTK types and calls that put image data on screen.
    "MemoryTexture",
    "Pixbuf",
    "Picture",
    "set_paintable",
    "for_paintable",
];

/// Every `.rs` file under `dir`, as a path relative to `root`.
fn rust_sources(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read source dir").flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_sources(root, &path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let relative = path.strip_prefix(root).expect("under src");
            out.push(relative.to_string_lossy().into_owned());
        }
    }
}

/// Before the preview, nothing in this crate could show a picture at all.
/// Now exactly one thing can, and this keeps it at one: a second image path
/// (another widget, another type, a thumbnail on the review page) has to
/// be added to the list above, where it will be read by whoever reviews it.
#[test]
fn only_the_preview_handles_a_picture() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &src, &mut files);
    assert!(
        files.iter().any(|f| f == "components/preview.rs"),
        "the walk did not find the preview itself: {files:?}"
    );

    let mut strays = Vec::new();
    for file in &files {
        if PICTURE_SOURCES.iter().any(|(allowed, _)| allowed == file) {
            continue;
        }
        let text = std::fs::read_to_string(src.join(file)).expect("read source");
        for token in PICTURE_TOKENS {
            if text.contains(token) {
                strays.push(format!("{file}: {token}"));
            }
        }
    }
    assert!(
        strays.is_empty(),
        "picture handling outside the camera preview (issue #47):\n{}",
        strays.join("\n")
    );

    // The list must not outlive what it lists: an entry for a file that no
    // longer touches a picture is a standing permission nobody is using.
    for (allowed, _) in PICTURE_SOURCES {
        let text = std::fs::read_to_string(src.join(allowed))
            .unwrap_or_else(|e| panic!("{allowed} is listed and cannot be read: {e}"));
        assert!(
            PICTURE_TOKENS.iter().any(|t| text.contains(t)),
            "{allowed} is listed as handling the preview and does not"
        );
    }
}

// ===========================================================================
// The recognition test (issue #51): the other exception, and its limits
// ===========================================================================
//
// What the owner agreed to, and what the daemon enforces: a connection that
// has unlocked the manager may run one verification against its own user's
// profiles and is told the verdict, the similarity and the line a login
// accepts from as whole percentages, and whether the liveness check passed.
// It is a method reply, never a signal; it is no login and counts for
// nothing.
//
// "score" and "threshold" stay in the forbidden list, for field names and
// for strings alike. On this side of the bus that leaves three things to
// hold, and one check for each: the report cannot be serialized, it is
// handled in a known handful of source files and no others, and every string
// the page can show for it is in the registry above, where the wording scan
// reads it. (`recognition_test.rs` holds the wording itself to "similarity".)

/// `RecognitionReport` must not implement `Serialize`: the view model does,
/// every field of it is scanned above, and a report that cannot be
/// serialized cannot become one of those fields. If this stops compiling
/// ("type annotations needed"), somebody has derived `Serialize` for it:
/// take the derive out again rather than this check.
const _: fn() = || {
    trait AmbiguousIfSerialize<A> {
        fn probe() {}
    }
    impl<T: ?Sized> AmbiguousIfSerialize<()> for T {}
    struct IsSerialize;
    impl<T: ?Sized + serde::Serialize> AmbiguousIfSerialize<IsSerialize> for T {}
    let _ = <namtor_ui::client::RecognitionReport as AmbiguousIfSerialize<_>>::probe;
};

/// The source files that may handle a recognition report, and what each
/// does with it. Anything else under `src/` that names one of
/// [`REPORT_TOKENS`] fails `only_the_recognition_test_handles_a_report`.
const REPORT_SOURCES: &[(&str, &str)] = &[
    (
        "components/recognition_test.rs",
        "turns a report into the two lines of the result row",
    ),
    (
        "app.rs",
        "runs the test off the main thread and hands the reply to the row",
    ),
    ("client.rs", "re-exports the types"),
];

/// What handling a report looks like in this crate's source.
const REPORT_TOKENS: &[&str] = &[
    "RecognitionReport",
    "RecognitionVerdict",
    "LivenessCheck",
    "test_recognition",
    "similarity_percent",
    "accept_from_percent",
];

/// The presenter and its model are the part of the app that is cloned,
/// compared and serializable. The report goes past them, from the reply to
/// the widget, and this keeps it that way: a second place that reads the
/// similarity (a column in the profile list, a line in the model) has to be
/// added to the list above, where it will be read by whoever reviews it.
#[test]
fn only_the_recognition_test_handles_a_report() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&src, &src, &mut files);
    assert!(
        files.iter().any(|f| f == "presenter.rs") && files.iter().any(|f| f == "view_model.rs"),
        "the walk did not find the presenter and its model: {files:?}"
    );

    let mut strays = Vec::new();
    for file in &files {
        if REPORT_SOURCES.iter().any(|(allowed, _)| allowed == file) {
            continue;
        }
        let text = std::fs::read_to_string(src.join(file)).expect("read source");
        for token in REPORT_TOKENS {
            if text.contains(token) {
                strays.push(format!("{file}: {token}"));
            }
        }
    }
    assert!(
        strays.is_empty(),
        "a recognition report handled outside the recognition test (issue #51):\n{}",
        strays.join("\n")
    );

    for (allowed, _) in REPORT_SOURCES {
        let text = std::fs::read_to_string(src.join(allowed))
            .unwrap_or_else(|e| panic!("{allowed} is listed and cannot be read: {e}"));
        assert!(
            REPORT_TOKENS.iter().any(|t| text.contains(t)),
            "{allowed} is listed as handling a report and does not"
        );
    }
}

/// Every string literal handed to `tr(` or `tr_args(` in `src`, with the
/// escapes of a Rust string literal undone.
fn translated_literals(src: &str) -> Vec<String> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        // Compared as bytes: `i` walks the source a byte at a time and is
        // not always on a character boundary.
        let call = ["tr_args(", "tr("]
            .into_iter()
            .find(|c| bytes[i..].starts_with(c.as_bytes()));
        let standalone = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let Some(call) = call.filter(|_| standalone) else {
            i += 1;
            continue;
        };
        let mut j = i + call.len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j >= bytes.len() || bytes[j] != b'"' {
            // Not a literal: `tr(dest.title())` and the like.
            i = j;
            continue;
        }
        let mut literal = String::new();
        let mut chars = src[j + 1..].char_indices().peekable();
        let mut end = src.len();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => {
                    end = j + 1 + at + 1;
                    break;
                }
                '\\' => match chars.next() {
                    // A line continuation: the newline and the indentation
                    // after it are not part of the string.
                    Some((_, '\n')) => {
                        while chars.peek().is_some_and(|(_, w)| w.is_whitespace()) {
                            chars.next();
                        }
                    }
                    Some((_, 'n')) => literal.push('\n'),
                    Some((_, escaped)) => literal.push(escaped),
                    None => {}
                },
                other => literal.push(other),
            }
        }
        out.push(literal);
        i = end;
    }
    out
}

/// The registry above is a list somebody has to keep. For the recognition
/// test it is checked against the source, both ways: a string the page can
/// show and the wording scan has never read, or an entry for a string that
/// is no longer there, fails here.
#[test]
fn the_registry_lists_every_string_of_the_recognition_test() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/components/recognition_test.rs");
    let source = std::fs::read_to_string(&path).expect("read the component");
    let in_source: std::collections::BTreeSet<String> =
        translated_literals(&source).into_iter().collect();
    let in_registry: std::collections::BTreeSet<String> = UI_STRING_REGISTRY
        .iter()
        .filter(|(file, _)| *file == "recognition_test.rs")
        .map(|(_, s)| (*s).to_string())
        .collect();

    assert!(
        in_source.len() >= 20,
        "the extractor found too little to be believed: {in_source:?}"
    );
    assert!(
        in_source.contains("Similarity {} % (accepted from {} %)"),
        "a literal on the line after its call is found: {in_source:?}"
    );
    assert!(
        in_source
            .iter()
            .any(|s| s.ends_with("Try again in a moment.")
                && s.starts_with("An enrollment, a login")
                && !s.contains("  ")),
        "a literal continued over two lines is joined: {in_source:?}"
    );

    let unregistered: Vec<_> = in_source.difference(&in_registry).collect();
    assert!(
        unregistered.is_empty(),
        "strings the page can show that are not in UI_STRING_REGISTRY: {unregistered:#?}"
    );
    let stale: Vec<_> = in_registry.difference(&in_source).collect();
    assert!(
        stale.is_empty(),
        "registry entries for strings recognition_test.rs no longer has: {stale:#?}"
    );
}

/// The shell says the most when the app cannot be used: the pages for a
/// daemon that is being contacted, cannot be reached, is locked, cannot ask
/// for a password, or is another version. Every string it hands to
/// `tr()`/`tr_args()` has to be in the registry, where the wording scan
/// reads it.
///
/// One way only: the registry also lists strings the shell passes on from
/// elsewhere (the destination titles), which are not literals in its source.
#[test]
fn the_registry_lists_every_string_of_the_shell() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/shell.rs");
    let source = std::fs::read_to_string(&path).expect("read the shell");
    let in_source: std::collections::BTreeSet<String> =
        translated_literals(&source).into_iter().collect();
    let in_registry: std::collections::BTreeSet<String> = UI_STRING_REGISTRY
        .iter()
        .filter(|(file, _)| *file == "shell.rs")
        .map(|(_, s)| (*s).to_string())
        .collect();

    assert!(
        in_source.len() >= 40,
        "the extractor found too little to be believed: {in_source:?}"
    );
    assert!(
        in_source.contains("No password dialog could be shown")
            && in_source.contains("Waiting for authentication…"),
        "the gate pages are among them: {in_source:?}"
    );
    let unregistered: Vec<_> = in_source.difference(&in_registry).collect();
    assert!(
        unregistered.is_empty(),
        "strings the shell can show that are not in UI_STRING_REGISTRY: {unregistered:#?}"
    );
}

// ===========================================================================
// Translations: what the template is extracted from (issue #65)
// ===========================================================================

/// `src` without the lines that are only a comment. A doc comment may show a
/// `tr("…")` call as an example, and that is not a string of the app.
fn without_comment_lines(src: &str) -> String {
    src.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `packaging/po/POTFILES.in` is the list of sources the translation
/// template is extracted from. A source that hands strings to `tr()` or
/// `tr_args()` and is not on it has strings no translator ever sees: the
/// list had seven files where thirteen had strings, among them the whole
/// Authentication and System pages.
///
/// Derived from the source tree, like the registry's coverage above, so
/// that the next file with a `tr()` call in it fails here until it is
/// listed. The other way round as well: a path on the list that is not a
/// source with strings is a line somebody will copy.
#[test]
fn potfiles_lists_every_source_that_has_translatable_strings() {
    use std::collections::BTreeSet;

    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = crate_dir
        .parent()
        .and_then(std::path::Path::parent)
        .expect("the crate is two levels below the repository root");
    let potfiles = repo.join("packaging/po/POTFILES.in");
    let listed: BTreeSet<String> = std::fs::read_to_string(&potfiles)
        .unwrap_or_else(|e| panic!("read {}: {e}", potfiles.display()))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect();

    let src = crate_dir.join("src");
    let mut files = Vec::new();
    rust_sources(&src, &src, &mut files);
    let with_strings: BTreeSet<String> = files
        .iter()
        .filter(|file| {
            let text = std::fs::read_to_string(src.join(file)).expect("read source");
            !translated_literals(&without_comment_lines(&text)).is_empty()
        })
        .map(|file| format!("crates/namtor-ui/src/{file}"))
        .collect();

    // The walk and the extractor have to be believed before their verdict
    // is: these have strings, and these have none.
    for known in [
        "shell.rs",
        "app.rs",
        "components/pam_services.rs",
        "view_model.rs",
    ] {
        assert!(
            with_strings.contains(&format!("crates/namtor-ui/src/{known}")),
            "{known} has translatable strings and was not found: {with_strings:?}"
        );
    }
    for none in ["lib.rs", "presenter.rs", "client.rs", "components/mod.rs"] {
        assert!(
            !with_strings.contains(&format!("crates/namtor-ui/src/{none}")),
            "{none} hands no string literal to tr() and was counted: {with_strings:?}"
        );
    }

    let missing: Vec<_> = with_strings.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "sources with translatable strings that are not in packaging/po/POTFILES.in \
         (add them, one path a line): {missing:#?}"
    );
    let stale: Vec<_> = listed.difference(&with_strings).collect();
    assert!(
        stale.is_empty(),
        "packaging/po/POTFILES.in lists paths that are not sources of this app with \
         translatable strings (remove them): {stale:#?}"
    );
}
