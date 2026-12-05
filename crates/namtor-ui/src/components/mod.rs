// SPDX-License-Identifier: GPL-3.0-only
//! UI components for the Nam-tor management application.
//!
//! This module provides the visual building blocks for the application,
//! ensuring consistency with the design system defined in `DESIGN.md`.

pub mod enrollment;
pub mod pam_services;
pub mod preview;
pub mod profile_list;
pub mod recognition_test;
pub mod recovery;
pub mod review;
pub mod scan_feedback;
pub mod system_status;

pub use enrollment::EnrollmentViewComponent;
pub use profile_list::{ProfileListView, RenameCallback, ToggleCallback};
pub use recognition_test::RecognitionTestView;
pub use recovery::RecoveryView;
pub use review::ReviewViewComponent;
