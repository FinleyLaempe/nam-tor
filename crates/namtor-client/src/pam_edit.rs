// SPDX-License-Identifier: GPL-3.0-only
//! Switching face authentication on or off for a PAM service.
//!
//! The daemon cannot do this. It runs as the system user `namtor`, without
//! capabilities and under `ProtectSystem=strict`, and /etc/pam.d is root's:
//! the edit it used to attempt failed with "read-only file system" (issue
//! #89). Making it able to would also let a compromised daemon switch face
//! authentication on for sudo and then approve its own request. So the app
//! runs the transactional editor as root through pkexec, which asks for an
//! administrator's password under the polkit action `org.namtor.pam-edit`.

use std::path::{Path, PathBuf};
use std::process::Command;

use namtor_pam_config::app::exit;

use crate::types::{ManagerError, ManagerResult};

/// The installed `namtor` executable. pkexec picks the polkit action by this
/// path and the first argument, so it must be the path the policy's
/// `org.freedesktop.policykit.exec.path` annotation names.
pub const NAMTOR_PROGRAM: &str = "/usr/bin/namtor";

/// The subcommand pkexec runs, and the policy's
/// `org.freedesktop.policykit.exec.argv1`.
pub const PAM_EDIT_SUBCOMMAND: &str = "pam-edit";

/// pkexec's status when the user dismissed the password dialog.
const PKEXEC_DISMISSED: i32 = 126;
/// pkexec's status when authorization was refused or could not be obtained.
const PKEXEC_REFUSED: i32 = 127;

/// Something that can switch face authentication on or off for a PAM
/// service.
pub trait PamEditor: Send + Sync {
    /// Insert (`enabled`) or remove the namtor block in `service_id`'s stack.
    fn set_enabled(&self, service_id: &str, enabled: bool) -> ManagerResult<()>;
}

/// The editor as root, through pkexec.
#[derive(Debug, Clone)]
pub struct Pkexec {
    program: PathBuf,
}

impl Default for Pkexec {
    fn default() -> Self {
        Self {
            program: PathBuf::from(NAMTOR_PROGRAM),
        }
    }
}

impl Pkexec {
    fn command(&self, service_id: &str, enabled: bool) -> Command {
        let mut cmd = Command::new("pkexec");
        cmd.arg(&self.program)
            .arg(PAM_EDIT_SUBCOMMAND)
            .arg(if enabled { "enable" } else { "disable" })
            .arg("--service")
            .arg(service_id);
        cmd
    }
}

impl PamEditor for Pkexec {
    fn set_enabled(&self, service_id: &str, enabled: bool) -> ManagerResult<()> {
        let out = self
            .command(service_id, enabled)
            .output()
            .map_err(|e| ManagerError::State(format!("could not run pkexec: {e}")))?;
        outcome(
            out.status.code(),
            &String::from_utf8_lossy(&out.stderr),
            &self.program,
        )
    }
}

/// What a finished `pkexec namtor pam-edit` says, from its exit status and
/// what it wrote to stderr. `None` is a process killed by a signal.
fn outcome(status: Option<i32>, stderr: &str, program: &Path) -> ManagerResult<()> {
    // The editor ends its report with `<prog>: <action> <id>: FAILED: <why>`;
    // pkexec writes one line of its own. The last line is the reason either
    // way.
    let line = stderr.lines().rev().find(|l| !l.trim().is_empty());
    let reason = line
        .map(|l| l.rsplit_once("FAILED: ").map_or(l, |(_, why)| why).trim())
        .unwrap_or("no reason given")
        .to_string();
    let Some(code) = status else {
        return Err(ManagerError::State(format!(
            "{} {PAM_EDIT_SUBCOMMAND} was killed",
            program.display()
        )));
    };
    match code {
        0 => Ok(()),
        PKEXEC_DISMISSED => Err(ManagerError::Denied(
            "the administrator password was not given".into(),
        )),
        // pkexec says the same status for "no", for "nobody could be asked"
        // and for its own failures; only its words tell them apart.
        PKEXEC_REFUSED if reason.contains("No authentication agent") => {
            Err(ManagerError::UnlockUnavailable(reason))
        }
        PKEXEC_REFUSED => Err(ManagerError::Denied(reason)),
        c if c == i32::from(exit::UNSUPPORTED) => Err(ManagerError::Unsupported(reason)),
        c if c == i32::from(exit::NOT_FOUND) => Err(ManagerError::NotFound(reason)),
        c if c == i32::from(exit::CONFLICT) => Err(ManagerError::Conflict(reason)),
        c if c == i32::from(exit::ROLLBACK) => Err(ManagerError::Rollback(reason)),
        _ => Err(ManagerError::State(reason)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(status: Option<i32>, stderr: &str) -> ManagerResult<()> {
        outcome(status, stderr, Path::new(NAMTOR_PROGRAM))
    }

    #[test]
    fn the_command_is_the_one_the_policy_names() {
        let cmd = Pkexec::default().command("sudo", true);
        assert_eq!(cmd.get_program(), "pkexec");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(
            args,
            [NAMTOR_PROGRAM, "pam-edit", "enable", "--service", "sudo"]
        );
        let cmd = Pkexec::default().command("sudo", false);
        assert_eq!(cmd.get_args().nth(2).unwrap(), "disable");
    }

    #[test]
    fn success_is_ok() {
        assert!(run(Some(0), "namtor pam-edit: enable sudo: OK\n").is_ok());
    }

    #[test]
    fn a_dismissed_dialog_is_a_refusal() {
        assert!(matches!(
            run(
                Some(126),
                "Error executing command as another user: Request dismissed\n"
            ),
            Err(ManagerError::Denied(_))
        ));
    }

    #[test]
    fn a_wrong_password_is_a_refusal_with_pkexecs_words() {
        let err = run(
            Some(127),
            "Error executing command as another user: Not authorized\n",
        )
        .unwrap_err();
        assert!(
            matches!(&err, ManagerError::Denied(r) if r.contains("Not authorized")),
            "{err:?}"
        );
    }

    #[test]
    fn no_polkit_agent_is_nobody_to_ask() {
        assert!(matches!(
            run(
                Some(127),
                "Error executing command as another user: No authentication agent found.\n"
            ),
            Err(ManagerError::UnlockUnavailable(_))
        ));
    }

    #[test]
    fn the_editors_refusals_keep_their_kind_and_reason() {
        let stderr = "namtor pam-edit: enable sshd: FAILED: no password fallback in sshd\n";
        let err = run(Some(i32::from(exit::UNSUPPORTED)), stderr).unwrap_err();
        assert!(
            matches!(&err, ManagerError::Unsupported(r) if r == "no password fallback in sshd"),
            "{err:?}"
        );
        assert!(matches!(
            run(Some(i32::from(exit::NOT_FOUND)), stderr),
            Err(ManagerError::NotFound(_))
        ));
        assert!(matches!(
            run(Some(i32::from(exit::CONFLICT)), stderr),
            Err(ManagerError::Conflict(_))
        ));
        assert!(matches!(
            run(Some(i32::from(exit::ROLLBACK)), stderr),
            Err(ManagerError::Rollback(_))
        ));
        assert!(matches!(
            run(Some(i32::from(exit::FAILED)), stderr),
            Err(ManagerError::State(_))
        ));
    }

    #[test]
    fn a_killed_editor_is_a_failure() {
        assert!(matches!(run(None, ""), Err(ManagerError::State(_))));
    }
}
