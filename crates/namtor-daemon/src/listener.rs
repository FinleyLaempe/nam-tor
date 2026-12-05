// SPDX-License-Identifier: GPL-3.0-only
//! Socket listener: `SO_PEERCRED` ACL + nonce + serialised request dispatch.
//!
//! The listener binds an `AF_UNIX` socket (mode 0660, owner root:namtor-auth),
//! accepts connections, checks credentials, issues a nonce, and dispatches
//! `AuthRequest`s to a `LifecycleDispatch` implementation. The camera is an
//! exclusive resource: auth requests are serialised by `camera_lock` (spec
//! §3.2). Status requests bypass the lock (read-only).
//!
//! Connections are served one at a time, in the order they arrived. That is
//! kept (issue #64): there is one camera, the lifecycle has one requester,
//! and a conversation is a camera open, one verification and a release. What
//! keeps one client from holding up the others is that a connection is
//! bounded, whatever its peer does:
//!
//! - every silence by [`IDLE_TIMEOUT`], a half-sent request included;
//! - its whole life by [`CONNECTION_BUDGET`], so that a peer which keeps
//!   talking is bounded too;
//! - a request by [`MAX_REQUEST_BYTES`], a reply nobody reads by the write
//!   timeout;
//! - a request being served by the dispatcher (a verification by its own
//!   timeout).
//!
//! So an authentication waits behind a connection for the budget and one
//! request at most, and behind one that has gone quiet for the idle timeout.
//! `pam_namtor` does not wait that long: it gives up after its own timeout
//! (five seconds by default) and the user is asked for the password.

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use namtor_proto::framing::{decode_bounded, encode, ProtoError};
use namtor_proto::pam::{
    AuthBody, AuthPhase, AuthReply, AuthRequest, HelloMsg, StatusReply, Verdict,
};

use crate::acl::{get_peer_creds, SocketAcl};
use crate::nonce::NonceService;
use crate::DaemonError;

/// Trait the listener dispatches to. The real lifecycle implementation lives in
/// [`crate::daemon::Daemon`] via `DaemonDispatcher`; tests use a stub so the
/// ACL/nonce/framing can be verified independently.
pub trait LifecycleDispatch: Send + Sync {
    /// Drive an auth request. The caller already holds `camera_lock`.
    fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError>;
    /// Read-only status snapshot; does not need `camera_lock`.
    fn snapshot(&self) -> StatusReply;
    /// Let time pass: give up what has outlived its bound, which is the warm
    /// stream of spec §5.5.2. The listener calls this every
    /// [`POLL_INTERVAL`], with or without a client, so it must not block.
    fn tick(&self) {}
}

/// How long the listener waits before it looks up again: [`Listener::accept_one`]
/// returns `Ok(None)` after this long so the caller can re-check its shutdown
/// flag, and a connection waiting for its next request wakes this often.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Longest a connection may stay silent: from the hello to its first request
/// and from each reply to the next request, measured to the request's last
/// byte.
///
/// `pam_namtor`, the only client there is, sends Prepare, Verify and Release
/// back to back from one thread (`namtor_pam::client::authenticate_reply`).
/// It asks the user nothing in between and shows its one message after it
/// has closed the socket, so nothing a person does or reads falls into such
/// a gap: a gap is the time it takes a thread to be scheduled. Two seconds
/// is orders of magnitude above that, and well inside the five seconds
/// another client waits for its hello (the module's default timeout, spec
/// §3.4), so an authentication queued behind a client that went quiet is
/// still served. A client closed here by mistake falls through to the
/// password, like every other failure of the socket.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest a connection may last, looked at whenever it is waited on for a
/// request.
///
/// The idle timeout does not bound a client that keeps talking, and with
/// connections served one at a time such a client would hold the socket,
/// and the capture it prepared, for as long as it liked. A conversation is
/// one camera open, one verification of five seconds at most
/// (`dispatch::VERIFY_TIMEOUT`) and a release; fifteen seconds is twice
/// what the slowest of those adds up to. A request in flight when the
/// budget runs out is finished, and the next one is not read.
pub const CONNECTION_BUDGET: Duration = Duration::from_secs(15);

/// Largest request read from a peer.
///
/// A request is under 200 bytes plus `rhost`, and a host name of the longest
/// kind (`NI_MAXHOST`, 1025 bytes) is about 6 KiB at JSON's worst escaping.
/// The framing's own limit is sized for the worker seam, 64 MiB, which a
/// peer of this socket could have the daemon allocate and parse.
pub const MAX_REQUEST_BYTES: u32 = 16 * 1024;

/// Time bounds on one connection. [`Default`] is what the daemon runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionLimits {
    /// See [`IDLE_TIMEOUT`]. Also how long a reply may wait to be taken.
    pub idle: Duration,
    /// See [`CONNECTION_BUDGET`].
    pub total: Duration,
}

impl Default for ConnectionLimits {
    fn default() -> Self {
        Self {
            idle: IDLE_TIMEOUT,
            total: CONNECTION_BUDGET,
        }
    }
}

/// The socket listener.
pub struct Listener {
    path: PathBuf,
    listener: std::os::unix::net::UnixListener,
    acl: SocketAcl,
    /// The uid the daemon runs as, for [`SocketAcl::OwnerOnly`].
    own_uid: u32,
    nonce: NonceService,
    camera_lock: Mutex<()>,
    dispatcher: Arc<dyn LifecycleDispatch>,
    limits: ConnectionLimits,
    /// Set by the daemon's signal handler. A connection that is open must
    /// not keep the daemon from stopping.
    shutdown: Option<&'static AtomicBool>,
}

impl Listener {
    /// Bind a new listener at `path` with the given ACL and dispatcher. A
    /// bare gid is [`SocketAcl::AuthGroup`]. Sets socket mode 0660 (chown to
    /// root:namtor-auth is left to systemd or the installer; tests skip
    /// chown if not root).
    pub fn bind(
        path: &std::path::Path,
        acl: impl Into<SocketAcl>,
        dispatcher: Arc<dyn LifecycleDispatch>,
    ) -> Result<Self, DaemonError> {
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        let listener = std::os::unix::net::UnixListener::bind(path)?;
        // `accept_one` polls explicitly; a blocking listener would swallow
        // EINTR inside `accept()` and never hand control back to the caller.
        listener.set_nonblocking(true)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
        Ok(Self::over(
            listener,
            path.to_path_buf(),
            acl.into(),
            dispatcher,
        ))
    }

    /// Socket-activation seam: adopt a pre-bound listener fd handed off by
    /// systemd (`LISTEN_FDS=1`). The fd must already be bound to the right
    /// path with the right mode/owner; systemd's `namtor-daemon.socket` unit
    /// handles that. `path` is recorded for status/diagnostics only.
    pub fn from_fd(
        fd: RawFd,
        path: PathBuf,
        acl: impl Into<SocketAcl>,
        dispatcher: Arc<dyn LifecycleDispatch>,
    ) -> Result<Self, DaemonError> {
        // SAFETY: caller guarantees `fd` is a valid, bound AF_UNIX listener
        // that we now own (systemd passes it with CLOEXEC cleared on the
        // LISTEN_FDS fds).
        let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(fd) };
        // See `bind`: `accept_one` polls, so the listener must not block.
        listener.set_nonblocking(true)?;
        Ok(Self::over(listener, path, acl.into(), dispatcher))
    }

    fn over(
        listener: std::os::unix::net::UnixListener,
        path: PathBuf,
        acl: SocketAcl,
        dispatcher: Arc<dyn LifecycleDispatch>,
    ) -> Self {
        Self {
            path,
            listener,
            acl,
            own_uid: nix::unistd::geteuid().as_raw(),
            nonce: NonceService::new(),
            camera_lock: Mutex::new(()),
            dispatcher,
            limits: ConnectionLimits::default(),
            shutdown: None,
        }
    }

    /// Test seam: override the auth_gid for ACL-branch testing without
    /// needing a real `namtor-auth` group.
    pub fn with_auth_gid(mut self, gid: u32) -> Self {
        self.acl = SocketAcl::AuthGroup(gid);
        self
    }

    /// Test seam: bound connections more tightly than the daemon does, so a
    /// test of the bounds does not take as long as they are.
    pub fn with_limits(mut self, limits: ConnectionLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Stop serving a connection once `flag` is set. Without it a connection
    /// is served until its peer leaves or its bounds run out, and a daemon
    /// told to stop waits for that.
    pub fn with_shutdown_flag(mut self, flag: &'static AtomicBool) -> Self {
        self.shutdown = Some(flag);
        self
    }

    fn shutting_down(&self) -> bool {
        self.shutdown
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Wait up to [`POLL_INTERVAL`] for one connection and serve it.
    ///
    /// Returns `Ok(Some(()))` when a connection was accepted and served to
    /// completion, and `Ok(None)` when the poll timed out or was interrupted
    /// by a signal — the caller must re-check its shutdown flag and call
    /// again. `accept()` on a blocking listener retries `EINTR` internally
    /// and would never return, which is why this polls explicitly; without it
    /// `SIGTERM` can only stop the daemon via `SIGKILL`.
    ///
    /// Every call is also a tick of the lifecycle's clock
    /// ([`LifecycleDispatch::tick`]): the caller's loop is the schedule on
    /// which a warm stream is given up, and it needs no client to arrive.
    pub fn accept_one(&self) -> Result<Option<()>, DaemonError> {
        self.dispatcher.tick();
        if !wait_readable(self.listener.as_raw_fd(), POLL_INTERVAL)? {
            return Ok(None);
        }
        let stream = match self.listener.accept() {
            Ok((stream, _)) => stream,
            // Another thread won the race for this connection.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        self.serve_connection(stream)?;
        Ok(Some(()))
    }

    /// Block until one connection has been accepted and served.
    ///
    /// One-shot seam for callers with no shutdown flag to re-check (tests,
    /// single-request harnesses). The daemon's main loop uses
    /// [`Listener::accept_one`] instead so a signal can interrupt it.
    pub fn accept_one_blocking(&self) -> Result<(), DaemonError> {
        loop {
            if self.accept_one()?.is_some() {
                return Ok(());
            }
        }
    }

    /// Serve one accepted connection, looping over requests until the client
    /// closes the connection, goes quiet for [`ConnectionLimits::idle`],
    /// outlives [`ConnectionLimits::total`], the daemon is told to stop, or
    /// an error occurs. The PAM client sends Prepare → Verify → Release on a
    /// single connection. Whatever ends it, a capture it left open is
    /// released.
    fn serve_connection(&self, stream: UnixStream) -> Result<(), DaemonError> {
        let budget_ends = Instant::now() + self.limits.total;
        let creds = get_peer_creds(&stream)?;
        tracing::debug!(peer_uid = creds.uid, peer_gid = creds.gid, "connection");
        if !self.acl.permits(&creds, self.own_uid) {
            tracing::warn!(peer_uid = creds.uid, "unauthorised connection refused");
            drop(stream);
            return Ok(());
        }
        // A peer that sends requests and reads no replies fills the socket
        // buffer, and a write into a full buffer waits for as long as the
        // peer likes.
        stream.set_write_timeout(Some(self.limits.idle))?;

        let nonce = self.nonce.issue();
        let hello = HelloMsg {
            server_version: 1,
            nonce,
        };
        let writer = stream.try_clone()?;
        let mut writer = std::io::BufWriter::new(writer);
        encode(&hello, &mut writer)?;
        writer.flush()?;

        let mut nonce_validated = false;
        let mut last_auth_body: Option<AuthBody> = None;
        let mut released = false;

        loop {
            let mut reader = RequestReader {
                listener: self,
                stream: &stream,
                deadline: (Instant::now() + self.limits.idle).min(budget_ends),
                ended: None,
            };
            let decoded = decode_bounded(&mut reader, MAX_REQUEST_BYTES);
            let value = match (decoded, reader.ended) {
                (Ok(v), _) => v,
                (Err(_), Some(WaitEnd::Shutdown)) => {
                    tracing::debug!(peer_uid = creds.uid, "connection closed for shutdown");
                    break;
                }
                (Err(_), Some(WaitEnd::Deadline)) => {
                    let capture_held = last_auth_body.is_some() && !released;
                    if Instant::now() >= budget_ends {
                        tracing::warn!(
                            peer_uid = creds.uid,
                            peer_pid = creds.pid,
                            capture_held,
                            "connection outlived its time budget; closed"
                        );
                    } else {
                        tracing::warn!(
                            peer_uid = creds.uid,
                            peer_pid = creds.pid,
                            capture_held,
                            "client went quiet; connection closed"
                        );
                    }
                    break;
                }
                (Err(ProtoError::Io(ref e)), None)
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                (Err(e), None) => {
                    self.ensure_release(&last_auth_body, &mut released);
                    return Err(e.into());
                }
            };
            let req: AuthRequest = match serde_json::from_value(value) {
                Ok(r) => r,
                Err(e) => {
                    self.ensure_release(&last_auth_body, &mut released);
                    return Err(e.into());
                }
            };

            match req {
                AuthRequest::Status => {
                    tracing::debug!(peer_uid = creds.uid, "status request");
                    let status = self.dispatcher.snapshot();
                    if let Err(e) = encode(&status, &mut writer) {
                        self.ensure_release(&last_auth_body, &mut released);
                        return Err(e.into());
                    }
                    if let Err(e) = writer.flush() {
                        self.ensure_release(&last_auth_body, &mut released);
                        return Err(e.into());
                    }
                }
                AuthRequest::Auth(body) => {
                    if body.rhost.is_some() {
                        tracing::warn!(peer_uid = creds.uid, "rhost set — refused");
                        let reply = AuthReply {
                            nonce: body.nonce,
                            verdict: Verdict::Refused,
                            score: 0.0,
                            reason: Some("remote authentication refused".into()),
                            // Spec §8.2, not one of the §8.3 conditions.
                            failure: None,
                        };
                        let _ = encode(&reply, &mut writer);
                        let _ = writer.flush();
                        // The only exit from this loop that skipped the
                        // cleanup. A client that sent a clean Prepare and then
                        // a Verify with rhost set left the capture open — and
                        // the IR emitter armed — for the whole warm window.
                        self.ensure_release(&last_auth_body, &mut released);
                        return Ok(());
                    }

                    if !nonce_validated {
                        if let Err(e) = self.nonce.validate_reply(nonce, body.nonce) {
                            tracing::warn!(peer_uid = creds.uid, error = %e, "nonce validation failed");
                            drop(stream);
                            return Err(e);
                        }
                        nonce_validated = true;
                    }

                    tracing::debug!(
                        peer_uid = creds.uid,
                        target_uid = body.target_uid,
                        phase = ?body.phase,
                        "auth request"
                    );
                    let _lock = self.camera_lock.lock().expect("camera_lock poisoned");

                    // Not only set: a Prepare or a Verify after a Release
                    // opens the capture again, and that one is owed a
                    // release of its own.
                    released = body.phase == AuthPhase::Release;
                    last_auth_body = Some(body.clone());

                    match self.dispatcher.dispatch(&body) {
                        Ok(reply) => {
                            tracing::info!(
                                peer_uid = creds.uid,
                                target_uid = body.target_uid,
                                verdict = ?reply.verdict,
                                "auth phase complete"
                            );
                            if let Err(e) = encode(&reply, &mut writer) {
                                self.ensure_release(&last_auth_body, &mut released);
                                return Err(e.into());
                            }
                            if let Err(e) = writer.flush() {
                                self.ensure_release(&last_auth_body, &mut released);
                                return Err(e.into());
                            }
                        }
                        Err(e) => {
                            let reply = AuthReply {
                                nonce: body.nonce,
                                verdict: Verdict::Unavailable,
                                score: 0.0,
                                reason: Some(e.to_string()),
                                failure: None,
                            };
                            let _ = encode(&reply, &mut writer);
                            let _ = writer.flush();
                        }
                    }
                }
            }
        }

        self.ensure_release(&last_auth_body, &mut released);
        Ok(())
    }

    /// Guarantee capture/emitter release if the client disconnects after
    /// Prepare/Verify without sending Release. Idempotent: safe to call
    /// after a real Release (released=true) or when no auth started.
    fn ensure_release(&self, last: &Option<AuthBody>, released: &mut bool) {
        if *released {
            return;
        }
        let Some(body) = last else {
            return;
        };
        let cleanup = AuthBody {
            nonce: body.nonce,
            target_uid: body.target_uid,
            phase: AuthPhase::Release,
            rhost: None,
            deadline_us: body.deadline_us,
        };
        let _lock = self.camera_lock.lock().expect("camera_lock poisoned");
        let _ = self.dispatcher.dispatch(&cleanup);
        *released = true;
        tracing::debug!(peer_uid = body.target_uid, "cleanup release dispatched");
    }

    /// Path the listener is bound to.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

/// Wait up to `wait` for `fd` to have something to read: a connection on a
/// listener; a request, the peer's hang-up or an error on a connection.
/// `Ok(false)` when the time ran out or a signal interrupted the wait.
fn wait_readable(fd: RawFd, wait: Duration) -> std::io::Result<bool> {
    // Rounded up to a millisecond: a wait cut to zero would spin.
    let timeout_ms = i32::try_from(wait.as_millis()).unwrap_or(i32::MAX).max(1);
    let mut fds = [libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }];
    // SAFETY: FFI call into `poll(2)`. `fds` is a valid, correctly-sized
    // array of `pollfd` that outlives the call, the length matches, and the
    // caller keeps `fd` open for the whole call.
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, timeout_ms) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(rc > 0)
}

/// Why a [`RequestReader`] stopped waiting for its request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitEnd {
    /// The request had not arrived in full by the deadline.
    Deadline,
    /// The daemon was told to stop.
    Shutdown,
}

/// Reads one request from a connection and gives up at `deadline`.
///
/// The deadline is for the request, not for each read of it: a peer that
/// sends a byte now and then gets no more time than one that sends nothing.
/// While it waits it wakes every [`POLL_INTERVAL`], as the accept loop does,
/// to see whether the daemon is stopping and to let the lifecycle's clock
/// run.
struct RequestReader<'a> {
    listener: &'a Listener,
    stream: &'a UnixStream,
    deadline: Instant,
    /// Set when a read failed because the wait ended; the error itself
    /// reaches the caller through the framing, as an I/O error like any
    /// other.
    ended: Option<WaitEnd>,
}

impl Read for RequestReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.listener.shutting_down() {
                self.ended = Some(WaitEnd::Shutdown);
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            self.listener.dispatcher.tick();
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.ended = Some(WaitEnd::Deadline);
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            if wait_readable(self.stream.as_raw_fd(), left.min(POLL_INTERVAL))? {
                break;
            }
        }
        // Readable: bytes, the peer's hang-up or an error. None of them
        // blocks.
        let mut stream = self.stream;
        stream.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use namtor_proto::framing::decode;
    use namtor_proto::pam::AuthPhase;
    use std::io::{BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    /// Stub dispatcher: returns Unavailable for auth, closed status for status.
    struct StubDispatcher {
        call_count: AtomicU64,
    }

    impl StubDispatcher {
        fn new() -> Self {
            Self {
                call_count: AtomicU64::new(0),
            }
        }
    }

    impl LifecycleDispatch for StubDispatcher {
        fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError> {
            self.call_count.fetch_add(1, Ordering::Relaxed);
            Ok(AuthReply {
                nonce: body.nonce,
                verdict: Verdict::Unavailable,
                score: 0.0,
                reason: Some("stub".into()),
                failure: None,
            })
        }

        fn snapshot(&self) -> StatusReply {
            StatusReply {
                stream: namtor_proto::pam::StreamState::Closed,
                requester: None,
                warm_remaining_ms: None,
            }
        }
    }

    fn connect_and_hello(path: &Path) -> UnixStream {
        UnixStream::connect(path).expect("connect")
    }

    fn recv_msg(stream: &UnixStream) -> serde_json::Value {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        decode(&mut reader).expect("decode")
    }

    fn send_msg(stream: &UnixStream, msg: &impl serde::Serialize) {
        let mut writer = std::io::BufWriter::new(stream.try_clone().expect("clone"));
        encode(msg, &mut writer).expect("encode");
        writer.flush().expect("flush");
    }

    /// Spawn `accept_one_blocking` in a thread and return the handle.
    fn serve(listener: Listener) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let _ = listener.accept_one_blocking();
        })
    }

    #[test]
    fn accept_one_returns_none_on_poll_timeout() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let listener =
            Listener::bind(&sock, nix::unistd::getgid().as_raw() as u32, dispatcher).expect("bind");
        let start = Instant::now();
        // No client connects. The call must return within the poll timeout
        // instead of blocking forever, so the caller can observe SHUTDOWN.
        let got = listener.accept_one().expect("accept_one");
        assert!(got.is_none(), "expected timeout, got a connection");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn status_request_round_trips() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let listener =
            Listener::bind(&sock, nix::unistd::getgid().as_raw() as u32, dispatcher).expect("bind");

        let _h = serve(listener);
        let stream = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&stream)).expect("hello");
        assert_eq!(hello.server_version, 1);
        assert_eq!(hello.nonce.len(), 16);

        send_msg(&stream, &AuthRequest::Status);
        let status: StatusReply = serde_json::from_value(recv_msg(&stream)).expect("status");
        assert_eq!(status.stream, namtor_proto::pam::StreamState::Closed);
    }

    #[test]
    fn unauthorised_uid_connection_closed() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        if nix::unistd::getuid().is_root() {
            return;
        }
        let listener = Listener::bind(&sock, 999, dispatcher)
            .expect("bind")
            .with_auth_gid(999);

        let handle = std::thread::spawn(move || {
            listener.accept_one_blocking().expect("accept");
        });

        let mut stream = connect_and_hello(&sock);
        handle.join().expect("thread");

        // After accept_one returns, the connection is closed. A read should
        // return 0 (EOF) — no HelloMsg was sent.
        let mut buf = [0u8; 64];
        let n = stream.read(&mut buf).unwrap_or(0);
        assert_eq!(
            n, 0,
            "unauthorised connection should be closed with no data"
        );
    }

    #[test]
    fn rhost_set_returns_refused() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, dispatcher).expect("bind");

        let _h = serve(listener);
        let stream = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&stream)).expect("hello");

        let body = AuthBody {
            nonce: hello.nonce,
            target_uid: 1000,
            phase: AuthPhase::Verify,
            rhost: Some("10.0.0.1".into()),
            deadline_us: 5_000_000,
        };
        send_msg(&stream, &AuthRequest::Auth(body));

        let reply: AuthReply = serde_json::from_value(recv_msg(&stream)).expect("reply");
        assert_eq!(reply.verdict, Verdict::Refused);
    }

    #[test]
    fn auth_request_round_trips_with_stub() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, dispatcher).expect("bind");

        let _h = serve(listener);
        let stream = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&stream)).expect("hello");

        let body = AuthBody {
            nonce: hello.nonce,
            target_uid: 1000,
            phase: AuthPhase::Verify,
            rhost: None,
            deadline_us: 5_000_000,
        };
        send_msg(&stream, &AuthRequest::Auth(body));

        let reply: AuthReply = serde_json::from_value(recv_msg(&stream)).expect("reply");
        assert_eq!(reply.nonce, hello.nonce);
        assert_eq!(reply.verdict, Verdict::Unavailable);
    }

    #[test]
    fn first_auth_consumes_nonce() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, dispatcher).expect("bind");

        let _h = serve(listener);
        let stream = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&stream)).expect("hello");

        let body = AuthBody {
            nonce: hello.nonce,
            target_uid: 1000,
            phase: AuthPhase::Verify,
            rhost: None,
            deadline_us: 5_000_000,
        };
        send_msg(&stream, &AuthRequest::Auth(body));
        let reply: AuthReply = serde_json::from_value(recv_msg(&stream)).expect("reply");
        assert_eq!(reply.verdict, Verdict::Unavailable);
    }

    #[test]
    fn socket_mode_is_0660() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(StubDispatcher::new());
        let _listener = Listener::bind(&sock, 999, dispatcher).expect("bind");

        let meta = std::fs::metadata(&sock).expect("metadata");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o660, "socket mode should be 0660, got {mode:o}");
    }

    #[test]
    fn concurrent_connections_serialise_on_camera_lock() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let dispatcher = Arc::new(SlowDispatcher::new());
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, dispatcher).expect("bind");

        // SlowDispatcher sleeps 100ms in dispatch, so two concurrent auth
        // requests should take ~200ms total (serialised by camera_lock).
        let listener = Arc::new(listener);
        let l1 = Arc::clone(&listener);
        let l2 = Arc::clone(&listener);
        let t1 = std::thread::spawn(move || l1.accept_one_blocking());
        let t2 = std::thread::spawn(move || l2.accept_one_blocking());

        let s1 = connect_and_hello(&sock);
        let s2 = connect_and_hello(&sock);

        let h1: HelloMsg = serde_json::from_value(recv_msg(&s1)).expect("hello1");
        let h2: HelloMsg = serde_json::from_value(recv_msg(&s2)).expect("hello2");

        let body1 = AuthBody {
            nonce: h1.nonce,
            target_uid: 1,
            phase: AuthPhase::Verify,
            rhost: None,
            deadline_us: 5_000_000,
        };
        let body2 = AuthBody {
            nonce: h2.nonce,
            target_uid: 2,
            phase: AuthPhase::Verify,
            rhost: None,
            deadline_us: 5_000_000,
        };

        let start = Instant::now();
        send_msg(&s1, &AuthRequest::Auth(body1));
        send_msg(&s2, &AuthRequest::Auth(body2));

        let _r1: AuthReply = serde_json::from_value(recv_msg(&s1)).expect("reply1");
        let _r2: AuthReply = serde_json::from_value(recv_msg(&s2)).expect("reply2");
        let elapsed = start.elapsed();

        drop(s1);
        drop(s2);

        assert!(
            elapsed >= Duration::from_millis(180),
            "expected serialised dispatch (~200ms), got {elapsed:?}"
        );

        t1.join().expect("t1").expect("accept1");
        t2.join().expect("t2").expect("accept2");
    }

    struct SlowDispatcher;
    impl SlowDispatcher {
        fn new() -> Self {
            SlowDispatcher
        }
    }
    impl LifecycleDispatch for SlowDispatcher {
        fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError> {
            std::thread::sleep(Duration::from_millis(100));
            Ok(AuthReply {
                nonce: body.nonce,
                verdict: Verdict::Unavailable,
                score: 0.0,
                reason: None,
                failure: None,
            })
        }
        fn snapshot(&self) -> StatusReply {
            StatusReply {
                stream: namtor_proto::pam::StreamState::Closed,
                requester: None,
                warm_remaining_ms: None,
            }
        }
    }

    #[test]
    fn from_fd_adopts_pre_bound_listener() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sock");
        let bound = std::os::unix::net::UnixListener::bind(&path).expect("bind");
        let fd = bound.as_raw_fd();
        std::mem::forget(bound);

        let dispatcher = Arc::new(StubDispatcher::new());
        let gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::from_fd(fd, path.clone(), gid, dispatcher).expect("from_fd");

        assert_eq!(listener.path(), path);

        let t = std::thread::spawn(move || listener.accept_one_blocking().expect("accept"));
        let s = connect_and_hello(&path);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        assert_eq!(hello.server_version, 1);
        send_msg(&s, &AuthRequest::Status);
        let _status: StatusReply = serde_json::from_value(recv_msg(&s)).expect("status");
        drop(s);
        t.join().expect("join");
    }

    /// Dispatcher that records the sequence of phases it received.
    struct ReleaseTrackingDispatcher {
        phases: Arc<Mutex<Vec<AuthPhase>>>,
    }

    impl ReleaseTrackingDispatcher {
        fn new() -> (Self, Arc<Mutex<Vec<AuthPhase>>>) {
            let phases = Arc::new(Mutex::new(Vec::new()));
            let d = Self {
                phases: phases.clone(),
            };
            (d, phases)
        }
    }

    impl LifecycleDispatch for ReleaseTrackingDispatcher {
        fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError> {
            self.phases.lock().expect("phases").push(body.phase);
            Ok(AuthReply {
                nonce: body.nonce,
                verdict: match body.phase {
                    AuthPhase::Verify => Verdict::Match,
                    _ => Verdict::Unavailable,
                },
                score: 0.0,
                reason: None,
                failure: None,
            })
        }
        fn snapshot(&self) -> StatusReply {
            StatusReply {
                stream: namtor_proto::pam::StreamState::Closed,
                requester: None,
                warm_remaining_ms: None,
            }
        }
    }

    /// If the client disconnects after Verify without sending Release, the
    /// listener must dispatch a synthetic Release to guarantee capture/emitter
    /// cleanup.
    #[test]
    fn cleanup_release_on_disconnect_after_verify() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let (dispatcher, phases) = ReleaseTrackingDispatcher::new();
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, Arc::new(dispatcher)).expect("bind");

        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        let body = AuthBody {
            nonce: hello.nonce,
            target_uid: 1000,
            phase: AuthPhase::Verify,
            rhost: None,
            deadline_us: 5_000_000,
        };
        send_msg(&s, &AuthRequest::Auth(body));
        let _reply: AuthReply = serde_json::from_value(recv_msg(&s)).expect("reply");
        drop(s);
        h.join().expect("join");

        let recorded = phases.lock().expect("phases").clone();
        assert_eq!(
            recorded,
            vec![AuthPhase::Verify, AuthPhase::Release],
            "listener must dispatch cleanup Release after disconnect"
        );
    }

    /// A refused rhost after a clean Prepare must still release the capture.
    ///
    /// The rhost refusal was the one exit from the connection loop that skipped
    /// `ensure_release`, so this sequence left the capture open — and the IR
    /// emitter armed — for the whole warm window.
    #[test]
    fn rhost_refusal_after_prepare_releases_the_capture() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let (dispatcher, phases) = ReleaseTrackingDispatcher::new();
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, Arc::new(dispatcher)).expect("bind");
        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");

        send_msg(
            &s,
            &AuthRequest::Auth(AuthBody {
                nonce: hello.nonce,
                target_uid: 1000,
                phase: AuthPhase::Prepare,
                rhost: None,
                deadline_us: 5_000_000,
            }),
        );
        let _: AuthReply = serde_json::from_value(recv_msg(&s)).expect("prepare reply");

        send_msg(
            &s,
            &AuthRequest::Auth(AuthBody {
                nonce: hello.nonce,
                target_uid: 1000,
                phase: AuthPhase::Verify,
                rhost: Some("attacker.example".into()),
                deadline_us: 5_000_000,
            }),
        );
        let refused: AuthReply = serde_json::from_value(recv_msg(&s)).expect("refusal");
        assert_eq!(refused.verdict, Verdict::Refused);
        drop(s);
        h.join().expect("join");

        let recorded = phases.lock().expect("phases").clone();
        assert_eq!(
            recorded,
            vec![AuthPhase::Prepare, AuthPhase::Release],
            "a refused rhost must not leave the prepared capture open"
        );
    }

    /// If the client sends Release explicitly, the listener must NOT dispatch
    /// a second cleanup Release.
    #[test]
    fn explicit_release_prevents_cleanup_release() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let (dispatcher, phases) = ReleaseTrackingDispatcher::new();
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, Arc::new(dispatcher)).expect("bind");

        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        for phase in [AuthPhase::Verify, AuthPhase::Release] {
            let body = AuthBody {
                nonce: hello.nonce,
                target_uid: 1000,
                phase,
                rhost: None,
                deadline_us: 5_000_000,
            };
            send_msg(&s, &AuthRequest::Auth(body));
            let _reply: AuthReply = serde_json::from_value(recv_msg(&s)).expect("reply");
        }
        drop(s);
        h.join().expect("join");

        let recorded = phases.lock().expect("phases").clone();
        assert_eq!(
            recorded,
            vec![AuthPhase::Verify, AuthPhase::Release],
            "explicit Release must suppress cleanup Release"
        );
    }

    /// If no auth was started (only Status), no cleanup Release is dispatched.
    #[test]
    fn no_cleanup_release_without_auth() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let (dispatcher, phases) = ReleaseTrackingDispatcher::new();
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, Arc::new(dispatcher)).expect("bind");

        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let _hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        send_msg(&s, &AuthRequest::Status);
        let _status: StatusReply = serde_json::from_value(recv_msg(&s)).expect("status");
        drop(s);
        h.join().expect("join");

        let recorded = phases.lock().expect("phases").clone();
        assert!(recorded.is_empty(), "no auth → no cleanup Release");
    }

    // --- issue #64: a connection is bounded ----------------------------------

    /// How long a test waits for the listener to act on a client it should
    /// have given up on. Far above every bound a test sets, so that a slow
    /// machine does not fail one: a test that passes returns as soon as the
    /// listener has acted.
    const QUIET_WAIT: Duration = Duration::from_secs(4);

    /// Bounds a test can wait out. The budget is out of the way.
    const SHORT_IDLE: ConnectionLimits = ConnectionLimits {
        idle: Duration::from_millis(150),
        total: Duration::from_secs(60),
    };

    /// Bounds that end no connection within a test: whatever closes one has
    /// to be something else.
    const NO_BOUNDS: ConnectionLimits = ConnectionLimits {
        idle: Duration::from_secs(60),
        total: Duration::from_secs(60),
    };

    fn auth(nonce: [u8; 16], phase: AuthPhase) -> AuthRequest {
        AuthRequest::Auth(AuthBody {
            nonce,
            target_uid: 1000,
            phase,
            rhost: None,
            deadline_us: 5_000_000,
        })
    }

    /// A listener over a dispatcher that records the phases it is given.
    fn tracking_listener(
        limits: ConnectionLimits,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        Listener,
        Arc<Mutex<Vec<AuthPhase>>>,
    ) {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let (dispatcher, phases) = ReleaseTrackingDispatcher::new();
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, Arc::new(dispatcher))
            .expect("bind")
            .with_limits(limits);
        (tmp, sock, listener, phases)
    }

    /// Connect, take the hello and send `Prepare`: a client with a capture
    /// open and its next move to make.
    fn prepared_client(sock: &Path) -> (UnixStream, [u8; 16]) {
        let s = connect_and_hello(sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        send_msg(&s, &auth(hello.nonce, AuthPhase::Prepare));
        let _: AuthReply = serde_json::from_value(recv_msg(&s)).expect("prepare reply");
        (s, hello.nonce)
    }

    /// Whether the daemon closes `stream` within `wait`, having sent nothing
    /// more on it.
    fn closed_within(stream: &UnixStream, wait: Duration) -> bool {
        let mut stream = stream.try_clone().expect("clone");
        stream.set_read_timeout(Some(wait)).expect("read timeout");
        let mut byte = [0u8; 1];
        matches!(stream.read(&mut byte), Ok(0))
    }

    /// Serve `connections` connections, one after the other, on a thread.
    fn serve_n(listener: Listener, connections: usize) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            for _ in 0..connections {
                let _ = listener.accept_one_blocking();
            }
        })
    }

    /// Issue #64, the case it was filed for: a peer that passes the ACL,
    /// sends `Prepare` and then nothing. It kept the capture open, and the
    /// accept loop busy, for as long as it kept its connection.
    #[test]
    fn a_client_that_goes_quiet_after_prepare_is_closed_and_its_capture_released() {
        let (_tmp, sock, listener, phases) = tracking_listener(SHORT_IDLE);
        let h = serve(listener);

        let (s, _) = prepared_client(&sock);

        // From here on the client says nothing, and keeps its connection.
        assert!(
            closed_within(&s, QUIET_WAIT),
            "a client that has gone quiet must be closed by the daemon"
        );
        h.join().expect("join");
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Release],
            "the capture it prepared must be released"
        );
    }

    /// The same after a verification: the lifecycle's own timeout only
    /// covers a stream that is warming, and this one is past that.
    #[test]
    fn a_client_that_goes_quiet_after_verify_is_closed_and_its_capture_released() {
        let (_tmp, sock, listener, phases) = tracking_listener(SHORT_IDLE);
        let h = serve(listener);

        let (s, nonce) = prepared_client(&sock);
        send_msg(&s, &auth(nonce, AuthPhase::Verify));
        let _: AuthReply = serde_json::from_value(recv_msg(&s)).expect("verify reply");

        assert!(closed_within(&s, QUIET_WAIT));
        h.join().expect("join");
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Verify, AuthPhase::Release],
        );
    }

    /// A client that connects and never asks for anything holds no capture,
    /// and held the accept loop all the same.
    #[test]
    fn a_client_that_never_sends_a_request_is_closed() {
        let (_tmp, sock, listener, phases) = tracking_listener(SHORT_IDLE);
        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let _hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");

        assert!(closed_within(&s, QUIET_WAIT));
        h.join().expect("join");
        assert!(
            phases.lock().expect("phases").is_empty(),
            "nothing was prepared, so there is nothing to release"
        );
    }

    /// And the authentication that was waiting behind it is served, while
    /// the quiet client still holds its end open.
    #[test]
    fn the_next_connection_is_served_after_a_quiet_one() {
        let (_tmp, sock, listener, _phases) = tracking_listener(SHORT_IDLE);
        let _h = serve_n(listener, 2);

        let (quiet, _) = prepared_client(&sock);

        let next = connect_and_hello(&sock);
        next.set_read_timeout(Some(QUIET_WAIT)).expect("timeout");
        let mut reader = BufReader::new(next.try_clone().expect("clone"));
        let hello = decode(&mut reader);
        assert!(
            hello.is_ok(),
            "the next connection got no hello while a quiet one was open: {hello:?}"
        );
        send_msg(&next, &auth([0; 16], AuthPhase::Release));
        drop(quiet);
    }

    /// The daemon runs with the bounds it documents, not with whatever a
    /// test last set.
    #[test]
    fn a_listener_is_bounded_without_being_told_to_be() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let listener = Listener::bind(&sock, 0u32, Arc::new(StubDispatcher::new())).expect("bind");
        assert_eq!(
            listener.limits,
            ConnectionLimits {
                idle: IDLE_TIMEOUT,
                total: CONNECTION_BUDGET,
            }
        );
        assert!(listener.limits.idle < listener.limits.total);
    }

    /// A request that begins and never ends is a quiet client too: the bound
    /// is on the whole request, not on its first byte.
    #[test]
    fn a_request_that_is_never_finished_does_not_hold_the_connection() {
        let (_tmp, sock, listener, phases) = tracking_listener(SHORT_IDLE);
        let h = serve(listener);

        let (mut s, _) = prepared_client(&sock);

        // A header that announces 100 bytes, ten of them, and then nothing.
        s.write_all(&100u32.to_be_bytes()).expect("header");
        s.write_all(b"{\"kind\":\"a").expect("part of a body");
        s.flush().expect("flush");

        assert!(
            closed_within(&s, QUIET_WAIT),
            "a half-sent request must not keep the connection open"
        );
        let _ = h.join();
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Release],
        );
    }

    /// Nor does sending it slowly buy time. The limit is on the request: a
    /// byte every so often, each one well inside the limit, adds up to no
    /// more than silence does.
    #[test]
    fn a_request_sent_a_byte_at_a_time_gets_no_more_time_than_silence() {
        let limits = ConnectionLimits {
            idle: Duration::from_millis(400),
            total: Duration::from_secs(60),
        };
        let (_tmp, sock, listener, phases) = tracking_listener(limits);
        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        let mut frame = Vec::new();
        encode(&auth(hello.nonce, AuthPhase::Prepare), &mut frame).expect("encode");
        assert!(frame.len() > 100, "long enough to outlast the limit");

        // A byte every 50 ms: eight to a limit, and seconds to the frame's
        // end. The writer stops when the daemon has hung up.
        let mut trickle = s.try_clone().expect("clone");
        let started = Instant::now();
        let writer = std::thread::spawn(move || {
            for byte in frame {
                if trickle.write_all(&[byte]).is_err() {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        });

        assert!(closed_within(&s, QUIET_WAIT));
        let took = started.elapsed();
        let finished = writer.join().expect("writer");
        h.join().expect("join");
        assert!(!finished, "the request must not have been waited for");
        assert!(
            took < Duration::from_secs(2),
            "closed after {took:?}; the limit is 400 ms"
        );
        assert!(
            phases.lock().expect("phases").is_empty(),
            "a request that was never complete is not served"
        );
    }

    /// The idle limit says nothing about a client that keeps talking. Its
    /// budget does: served for that long, then closed, and what it prepared
    /// released.
    #[test]
    fn a_client_that_keeps_talking_is_closed_when_its_budget_is_spent() {
        let limits = ConnectionLimits {
            idle: Duration::from_secs(60),
            total: Duration::from_millis(600),
        };
        let (_tmp, sock, listener, phases) = tracking_listener(limits);
        let h = serve(listener);

        let (s, _) = prepared_client(&sock);
        s.set_read_timeout(Some(QUIET_WAIT)).expect("timeout");
        let started = Instant::now();
        let mut answered = 0u32;
        let mut reader = BufReader::new(s.try_clone().expect("clone"));
        let mut writer = s.try_clone().expect("clone");
        // Never quiet for more than 20 ms.
        while started.elapsed() < QUIET_WAIT {
            if encode(&AuthRequest::Status, &mut writer).is_err() {
                break;
            }
            if decode(&mut reader).is_err() {
                break;
            }
            answered += 1;
            std::thread::sleep(Duration::from_millis(20));
        }
        let took = started.elapsed();

        h.join().expect("join");
        assert!(answered > 0, "inside its budget the client is served");
        assert!(
            took < Duration::from_secs(3),
            "a talking client was still being served after {took:?}; its budget is 600 ms"
        );
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Release],
        );
    }

    /// A peer that sends requests and reads none of the replies fills the
    /// socket's buffer. The reply that no longer fits must not be waited on
    /// without end: the daemon would be held in a write, where neither bound
    /// above is looked at.
    #[test]
    fn a_client_that_reads_no_replies_does_not_hold_the_daemon_in_a_write() {
        let limits = ConnectionLimits {
            idle: Duration::from_millis(300),
            total: Duration::from_secs(60),
        };
        let (_tmp, sock, listener, _phases) = tracking_listener(limits);
        let _h = serve_n(listener, 2);

        let deaf = connect_and_hello(&sock);
        let _hello: HelloMsg = serde_json::from_value(recv_msg(&deaf)).expect("hello");
        let mut frame = Vec::new();
        encode(&AuthRequest::Status, &mut frame).expect("encode");
        deaf.set_nonblocking(true).expect("nonblocking");
        let mut flood = deaf.try_clone().expect("clone");
        // Far more requests than replies fit into a socket buffer. The
        // writes stop when the daemon no longer takes them.
        let started = Instant::now();
        let mut sent = 0u32;
        while sent < 200_000 && started.elapsed() < Duration::from_secs(2) {
            match flood.write(&frame) {
                Ok(n) if n == frame.len() => sent += 1,
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        assert!(sent > 0);

        let next = connect_and_hello(&sock);
        next.set_read_timeout(Some(QUIET_WAIT)).expect("timeout");
        let mut reader = BufReader::new(next.try_clone().expect("clone"));
        let hello = decode(&mut reader);
        assert!(
            hello.is_ok(),
            "the daemon is still writing to a client that reads nothing: {hello:?}"
        );
        drop(deaf);
    }

    /// A request is a few hundred bytes. A header that announces more than
    /// any request can be is refused when it is read, not after the daemon
    /// has made room for it and waited for it to arrive.
    #[test]
    fn an_oversized_request_is_refused_before_its_body_is_read() {
        let (_tmp, sock, listener, phases) = tracking_listener(NO_BOUNDS);
        let h = serve(listener);

        let mut s = connect_and_hello(&sock);
        let _hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        // One byte more than a request may have, none of them sent.
        s.write_all(&(MAX_REQUEST_BYTES + 1).to_be_bytes())
            .expect("header");
        s.flush().expect("flush");

        assert!(
            closed_within(&s, QUIET_WAIT),
            "an oversized request must be refused at its header"
        );
        let _ = h.join();
        assert!(phases.lock().expect("phases").is_empty());
    }

    /// The largest request the protocol can express fits: every field at its
    /// longest, and an `rhost` as long as a host name gets, escaped the
    /// expensive way.
    #[test]
    fn the_largest_request_there_can_be_fits_the_limit() {
        let longest = AuthRequest::Auth(AuthBody {
            nonce: [255; 16],
            target_uid: u32::MAX,
            phase: AuthPhase::Release,
            // NI_MAXHOST bytes, each one a six-byte escape in JSON.
            rhost: Some("\u{1}".repeat(1025)),
            deadline_us: u64::MAX,
        });
        let mut frame = Vec::new();
        encode(&longest, &mut frame).expect("encode");
        assert!(
            frame.len() - 4 <= MAX_REQUEST_BYTES as usize,
            "{} bytes",
            frame.len() - 4
        );
    }

    /// What is not a request ends the connection, and what the connection
    /// had prepared is released: bytes that are not JSON, JSON that is not a
    /// request, a request of a kind there is none of.
    #[test]
    fn a_malformed_request_ends_the_connection_and_releases_its_capture() {
        let not_json: &[u8] = b"\x00\x01\x02 not json";
        let not_a_request: &[u8] = br#"{"nonce":7}"#;
        let unknown_kind: &[u8] = br#"{"kind":"recognize","uid":1000}"#;
        let wrong_types: &[u8] = br#"{"kind":"auth","nonce":"abc","target_uid":-1}"#;
        for payload in [not_json, not_a_request, unknown_kind, wrong_types] {
            let (_tmp, sock, listener, phases) = tracking_listener(NO_BOUNDS);
            let h = serve(listener);

            let (mut s, _) = prepared_client(&sock);
            s.write_all(&(payload.len() as u32).to_be_bytes())
                .expect("header");
            s.write_all(payload).expect("payload");
            s.flush().expect("flush");

            let said = String::from_utf8_lossy(payload).into_owned();
            assert!(closed_within(&s, QUIET_WAIT), "{said}");
            let _ = h.join();
            assert_eq!(
                *phases.lock().expect("phases"),
                vec![AuthPhase::Prepare, AuthPhase::Release],
                "{said}"
            );
        }
    }

    /// A peer that leaves in the middle of a request is a peer that left.
    #[test]
    fn a_request_cut_off_by_a_disconnect_releases_the_capture() {
        let (_tmp, sock, listener, phases) = tracking_listener(NO_BOUNDS);
        let h = serve(listener);

        let (mut s, _) = prepared_client(&sock);
        s.write_all(&100u32.to_be_bytes()).expect("header");
        s.write_all(b"{\"kind\":\"a").expect("part of a body");
        drop(s);

        let _ = h.join();
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Release],
        );
    }

    /// `Release` marked the connection as cleaned up for good, so a client
    /// that prepared again on the same connection and then left kept the
    /// capture: nothing released it.
    #[test]
    fn a_capture_prepared_again_after_a_release_is_released_on_disconnect() {
        let (_tmp, sock, listener, phases) = tracking_listener(NO_BOUNDS);
        let h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        for phase in [AuthPhase::Prepare, AuthPhase::Release, AuthPhase::Prepare] {
            send_msg(&s, &auth(hello.nonce, phase));
            let _: AuthReply = serde_json::from_value(recv_msg(&s)).expect("reply");
        }
        drop(s);
        h.join().expect("join");

        assert_eq!(
            *phases.lock().expect("phases"),
            vec![
                AuthPhase::Prepare,
                AuthPhase::Release,
                AuthPhase::Prepare,
                AuthPhase::Release,
            ],
            "the second prepare must be released when the client leaves"
        );
    }

    /// SIGTERM sets a flag, and the flag was only looked at between
    /// connections: a daemon told to stop waited for its client to leave.
    #[test]
    fn a_quiet_client_does_not_keep_the_daemon_from_stopping() {
        static STOP: AtomicBool = AtomicBool::new(false);
        let (_tmp, sock, listener, phases) = tracking_listener(NO_BOUNDS);
        let listener = listener.with_shutdown_flag(&STOP);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let served = listener.accept_one_blocking().is_ok();
            let _ = tx.send(served);
        });

        let (s, _) = prepared_client(&sock);
        STOP.store(true, Ordering::Relaxed);

        let served = rx
            .recv_timeout(QUIET_WAIT)
            .expect("the listener must give the connection up once the daemon is stopping");
        assert!(served);
        assert_eq!(
            *phases.lock().expect("phases"),
            vec![AuthPhase::Prepare, AuthPhase::Release],
            "and release what the connection had prepared"
        );
        drop(s);
    }

    /// Counts the ticks it is given.
    struct TickCounter(AtomicU64);

    impl LifecycleDispatch for TickCounter {
        fn dispatch(&self, body: &AuthBody) -> Result<AuthReply, DaemonError> {
            StubDispatcher::new().dispatch(body)
        }
        fn snapshot(&self) -> StatusReply {
            StubDispatcher::new().snapshot()
        }
        fn tick(&self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The warm timeout of spec §5.5.2 was implemented and never ran:
    /// nothing called `tick`. The accept loop is what calls it now, and it
    /// needs no client to arrive.
    #[test]
    fn the_accept_loop_ticks_with_no_client() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let counter = Arc::new(TickCounter(AtomicU64::new(0)));
        let listener = Listener::bind(&sock, 0u32, counter.clone()).expect("bind");

        for _ in 0..3 {
            assert!(listener.accept_one().expect("accept_one").is_none());
        }

        assert_eq!(counter.0.load(Ordering::SeqCst), 3, "one tick a call");
    }

    /// A connection is served on the accept loop's thread. The clock must
    /// not stop for as long as it is open, or a client that keeps its
    /// connection keeps its warm stream.
    #[test]
    fn the_clock_runs_while_a_connection_is_open() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let counter = Arc::new(TickCounter(AtomicU64::new(0)));
        let our_gid = nix::unistd::getgid().as_raw() as u32;
        let listener = Listener::bind(&sock, our_gid, counter.clone())
            .expect("bind")
            .with_limits(NO_BOUNDS);
        let _h = serve(listener);

        let s = connect_and_hello(&sock);
        let _hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        // The connection is open and waited on from here.
        let at_hello = counter.0.load(Ordering::SeqCst);
        let deadline = Instant::now() + QUIET_WAIT;
        while counter.0.load(Ordering::SeqCst) < at_hello + 3 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            counter.0.load(Ordering::SeqCst) >= at_hello + 3,
            "no tick while a connection was open"
        );
        drop(s);
    }

    /// Without `namtor-auth` the socket is for root and for the user the
    /// daemon runs as. This process is that user.
    #[test]
    fn an_owner_only_socket_serves_the_daemons_own_user() {
        let tmp = tempfile::tempdir().expect("tmpdir");
        let sock = tmp.path().join("auth.sock");
        let listener = Listener::bind(&sock, SocketAcl::OwnerOnly, Arc::new(StubDispatcher::new()))
            .expect("bind");
        let _h = serve(listener);

        let s = connect_and_hello(&sock);
        let hello: HelloMsg = serde_json::from_value(recv_msg(&s)).expect("hello");
        assert_eq!(hello.server_version, 1);
    }
}
