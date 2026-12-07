// SPDX-License-Identifier: GPL-3.0-only
//! The polkit action the daemon asks about must be the one the package
//! installs, and the daemon must be allowed to ask.
//!
//! `SystemPolkit::unlock` passes an action id to `CheckAuthorization`. polkit
//! does not distinguish "this action is declared and you are not allowed" from
//! "there is no such action" — both come back unauthorised, and the daemon
//! fails closed. So a typo in either the Rust constant or the policy file
//! turns the unlock into a permanent refusal with no prompt, and every other
//! test still passes: none of them reads the policy file.
//!
//! The second half is issue #43. The daemon runs as the system user `namtor`
//! and asks about a caller who is somebody else. polkit answers that only for
//! root or for an action's owner, so an action without the owner annotation
//! is one the daemon may not ask about at all — every unlock was refused
//! with "Only trusted callers … can use CheckAuthorization()" before any
//! rule was looked at.

use std::path::PathBuf;

use namtor_client::pam_edit::{NAMTOR_PROGRAM, PAM_EDIT_SUBCOMMAND};
use namtor_daemon::dbus::action;

fn policy() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../packaging/polkit-1/actions/org.namtor.policy");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Each `<action id="…">` with the text of its element.
fn actions(xml: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(at) = rest.find(r#"<action id=""#) {
        let after = &rest[at + r#"<action id=""#.len()..];
        let Some(close) = after.find('"') else { break };
        let end = after.find("</action>").unwrap_or(after.len());
        out.push((after[..close].to_string(), after[close..end].to_string()));
        rest = &after[end..];
    }
    out
}

/// pkexec, not the daemon, asks about an action that names a program to run.
fn is_pkexec_action(body: &str) -> bool {
    body.contains("org.freedesktop.policykit.exec.path")
}

/// The actions the daemon may ask about.
fn daemon_actions() -> Vec<(String, String)> {
    actions(&policy())
        .into_iter()
        .filter(|(_, body)| !is_pkexec_action(body))
        .collect()
}

/// One action, one rule: whoever may manage face authentication may manage
/// all of it through the daemon. A second action would be a second password
/// prompt, or a privilege the daemon never asks about and an administrator
/// cannot therefore grant or withhold.
#[test]
fn the_policy_declares_exactly_the_action_the_daemon_asks_about() {
    let declared: Vec<String> = daemon_actions().into_iter().map(|(id, _)| id).collect();
    assert_eq!(declared, [action::MANAGE]);
}

/// Issue #89: the PAM editor is the one thing run through pkexec, and only
/// as `/usr/bin/namtor pam-edit`; any other `pkexec namtor` falls through
/// to polkit's own action. The daemon must not own it: a daemon that could
/// ask about it is one that could be granted it.
#[test]
fn only_the_pam_editor_runs_through_pkexec() {
    let pkexec: Vec<(String, String)> = actions(&policy())
        .into_iter()
        .filter(|(_, body)| is_pkexec_action(body))
        .collect();
    let [(id, body)] = pkexec.as_slice() else {
        panic!("expected one pkexec action, got {pkexec:?}");
    };
    assert_eq!(id, "org.namtor.pam-edit");
    // What the settings app runs (namtor_client::pam_edit) must be what the
    // annotations name, or pkexec asks about polkit's generic action.
    assert!(body.contains(&format!(
        r#"<annotate key="org.freedesktop.policykit.exec.path">{NAMTOR_PROGRAM}</annotate>"#
    )));
    assert!(body.contains(&format!(
        r#"<annotate key="org.freedesktop.policykit.exec.argv1">{PAM_EDIT_SUBCOMMAND}</annotate>"#
    )));
    assert!(!body.contains("org.freedesktop.policykit.owner"), "{id}");
}

/// Issue #43: without this annotation polkit refuses to answer the daemon.
#[test]
fn the_daemons_user_owns_the_action() {
    for (id, body) in daemon_actions() {
        assert!(
            body.contains(
                r#"<annotate key="org.freedesktop.policykit.owner">unix-user:namtor</annotate>"#
            ),
            "{id} has no owner annotation for the daemon's user, so polkit \
             will not let the daemon ask about it"
        );
    }
}

/// An administrator's password, asked every time: the daemon remembers the
/// answer for the life of the caller's connection, so polkit must not also
/// hand out a five-minute pass that outlives it.
#[test]
fn managing_takes_an_administrator_and_is_not_kept_by_polkit() {
    for (id, body) in actions(&policy()) {
        assert!(
            body.contains("<allow_active>auth_admin</allow_active>"),
            "{id}: an active local session must authenticate as an administrator"
        );
        assert!(
            body.contains("<allow_inactive>auth_admin</allow_inactive>"),
            "{id}: so must an inactive one"
        );
        assert!(
            body.contains("<allow_any>no</allow_any>"),
            "{id}: a remote session is refused; it has sudo"
        );
        assert!(!body.contains("_keep"), "{id}: no polkit-side retention");
    }
}

/// The id is spelled in the reverse-DNS form polkit expects; a bare name
/// would be accepted by the parser above and rejected by polkit.
#[test]
fn the_id_is_namespaced() {
    assert!(action::MANAGE.starts_with("org.namtor."));
    assert!(!action::MANAGE.ends_with('.'));
}
