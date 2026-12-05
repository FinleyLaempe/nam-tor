// SPDX-License-Identifier: GPL-3.0-only
//! Socket ACL: `SO_PEERCRED` extraction + uid-0-or-`namtor-auth`-group decision.
//!
//! Every connection is credential-checked via `SO_PEERCRED` (spec §3.2). The
//! caller must be uid 0 (root) or a member of group `namtor-auth` (for display
//! managers like GDM). No other caller is served.

use std::os::fd::AsFd;

use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};

use crate::DaemonError;

/// Peer credentials extracted from a connected `AF_UNIX` socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCreds {
    pub pid: i32,
    pub uid: u32,
    pub gid: u32,
}

/// Read `SO_PEERCRED` from a connected Unix socket.
pub fn get_peer_creds<F: AsFd>(stream: &F) -> Result<PeerCreds, DaemonError> {
    let creds = getsockopt(stream, PeerCredentials)
        .map_err(|e| DaemonError::Socket(format!("SO_PEERCRED: {e}")))?;
    Ok(PeerCreds {
        pid: creds.pid(),
        uid: creds.uid(),
        gid: creds.gid(),
    })
}

/// Authorise a peer: uid 0 OR member of `namtor-auth` (gid match).
pub fn authorise(creds: &PeerCreds, namtor_auth_gid: u32) -> bool {
    creds.uid == 0 || creds.gid == namtor_auth_gid
}

/// Who may use the PAM socket.
///
/// A type of its own because "the group could not be resolved" is not a
/// group. The daemon used to stand a gid of 0 in for it, which
/// [`authorise`] reads as "the auth group is root's": every peer whose
/// group is 0 was let in, whatever its user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketAcl {
    /// Root, and peers whose group is `namtor-auth`, by its gid (spec §3.2).
    AuthGroup(u32),
    /// `namtor-auth` could not be resolved, so no peer can be shown to be a
    /// member of it: root and the daemon's own user, and nobody else.
    OwnerOnly,
}

impl SocketAcl {
    /// Whether a peer with `creds` may use the socket of a daemon that runs
    /// as `own_uid`.
    pub fn permits(self, creds: &PeerCreds, own_uid: u32) -> bool {
        match self {
            Self::AuthGroup(gid) => authorise(creds, gid),
            Self::OwnerOnly => creds.uid == 0 || creds.uid == own_uid,
        }
    }
}

impl From<u32> for SocketAcl {
    /// A bare gid is the gid of `namtor-auth`.
    fn from(namtor_auth_gid: u32) -> Self {
        Self::AuthGroup(namtor_auth_gid)
    }
}

/// Resolve the `namtor-auth` group's GID from `/etc/group`.
///
/// Returns an error if the group is not found.
pub fn resolve_namtor_auth_gid() -> Result<u32, DaemonError> {
    resolve_namtor_auth_gid_in(std::path::Path::new("/etc/group"))
}

/// Resolve the `namtor-auth` group's GID from an arbitrary group file.
///
/// Tests pass their own fixture here. This used to be an `NAMTOR_GROUP_FILE`
/// env override, which was wrong twice over: the env var is process-global,
/// so the two tests that set it raced and whichever ran second read the
/// other's fixture or the live `/etc/group`; and it let anything that could
/// set the daemon's environment redirect the group membership check that
/// decides who may authenticate.
pub fn resolve_namtor_auth_gid_in(path: &std::path::Path) -> Result<u32, DaemonError> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| DaemonError::Acl(format!("read {}: {e}", path.display())))?;
    for line in contents.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        if fields.len() >= 3 && fields[0] == "namtor-auth" {
            let gid = fields[2]
                .parse::<u32>()
                .map_err(|e| DaemonError::Acl(format!("parse namtor-auth gid: {e}")))?;
            return Ok(gid);
        }
    }
    Err(DaemonError::Acl("namtor-auth group not found".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::socket::{socketpair, AddressFamily, SockFlag, SockType};
    use nix::unistd::{getgid, getuid};

    #[test]
    fn get_peer_creds_returns_own_uid_gid() {
        let (a, b) = socketpair(
            AddressFamily::Unix,
            SockType::Stream,
            None,
            SockFlag::empty(),
        )
        .expect("socketpair");
        let creds = get_peer_creds(&a).expect("get_peer_creds");
        assert_eq!(creds.uid, getuid().as_raw() as u32);
        assert_eq!(creds.gid, getgid().as_raw() as u32);
        drop((a, b));
    }

    #[test]
    fn authorise_root_passes() {
        let creds = PeerCreds {
            pid: 1,
            uid: 0,
            gid: 0,
        };
        assert!(authorise(&creds, 1000));
    }

    #[test]
    fn authorise_auth_group_member_passes() {
        let creds = PeerCreds {
            pid: 1,
            uid: 1000,
            gid: 1000,
        };
        assert!(authorise(&creds, 1000));
    }

    #[test]
    fn authorise_unauthorised_uid_fails() {
        let creds = PeerCreds {
            pid: 1,
            uid: 1000,
            gid: 999,
        };
        assert!(!authorise(&creds, 1000));
    }

    /// A non-root uid whose gid does not match the auth group is rejected,
    /// while root passes regardless of gid. Proves the ACL cannot be spoofed
    /// by a peer that sets its gid to a non-auth value, and that root is the
    /// only gid-independent bypass.
    #[test]
    fn authorise_rejects_spoofed_non_root_non_auth_group() {
        let spoofed = PeerCreds {
            pid: 1,
            uid: 1000,
            gid: 999,
        };
        assert!(
            !authorise(&spoofed, 1000),
            "non-root with non-auth gid must be rejected"
        );
        let root = PeerCreds {
            pid: 1,
            uid: 0,
            gid: 999,
        };
        assert!(authorise(&root, 1000), "root must pass regardless of gid");
    }

    /// With the group, the ACL is `authorise`: root and the group.
    #[test]
    fn an_auth_group_acl_is_root_and_the_group() {
        let acl = SocketAcl::from(998);
        assert_eq!(acl, SocketAcl::AuthGroup(998));
        let peer = |uid, gid| PeerCreds { pid: 1, uid, gid };
        assert!(acl.permits(&peer(0, 0), 970));
        assert!(acl.permits(&peer(120, 998), 970));
        assert!(!acl.permits(&peer(120, 120), 970));
        assert!(
            !acl.permits(&peer(970, 970), 970),
            "the daemon's own user is not a member unless its group says so"
        );
    }

    /// Without it, the group does not come into it at all: gid 0 is a group
    /// like any other, and it used to be what the daemon fell back to.
    #[test]
    fn an_owner_only_acl_is_root_and_the_daemon_whatever_the_group() {
        let acl = SocketAcl::OwnerOnly;
        let peer = |uid, gid| PeerCreds { pid: 1, uid, gid };
        assert!(acl.permits(&peer(0, 0), 970));
        assert!(acl.permits(&peer(0, 12345), 970));
        assert!(acl.permits(&peer(970, 970), 970));
        for gid in [0, 970, 998, 1000, u32::MAX] {
            assert!(!acl.permits(&peer(1000, gid), 970), "gid {gid}");
        }
    }

    #[test]
    fn resolve_gid_from_temp_group_file() {
        let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
        std::fs::write(tmp.path(), "root:x:0:\nnamtor-auth:x:998:gdm\n").expect("write");
        let gid = resolve_namtor_auth_gid_in(tmp.path()).expect("resolve");
        assert_eq!(gid, 998);
    }

    #[test]
    fn resolve_gid_missing_group_errors() {
        let tmp = tempfile::NamedTempFile::new().expect("tmpfile");
        std::fs::write(tmp.path(), "root:x:0:\nother:x:1:\n").expect("write");
        let err = resolve_namtor_auth_gid_in(tmp.path()).unwrap_err();
        assert!(matches!(err, DaemonError::Acl(_)));
    }

    #[test]
    fn resolve_gid_unreadable_group_file_errors() {
        let err = resolve_namtor_auth_gid_in(std::path::Path::new("/nonexistent/namtor/group"))
            .unwrap_err();
        assert!(matches!(err, DaemonError::Acl(_)));
    }
}
