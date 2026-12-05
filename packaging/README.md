# Nam-tor packaging

> **Experimental preview.** Do not enable on security-sensitive PAM services.
> No G1-G5 production gate has passed with measured evidence. See
> [`docs/evidence/status-audit.md`](../docs/evidence/status-audit.md) for the
> authoritative readiness ledger.

Systemd units, sysusers/tmpfiles drop-ins, and the versioned install + model
provenance manifests.

## Layout

| File | Purpose |
|---|---|
| `install-manifest.toml` | Versioned DESTDIR manifest: every installable file's path, mode, owner, group, source, and symlink flag. Schema-versioned for migrations. |
| `model-manifest.toml` | Signed model manifest: per model, the source URL, sha256, tensor contract, licence URL + sha256, redistribution policy, target arch. The daemon consults this at startup. |
| `stage.sh` | Deterministic DESTDIR staging from `install-manifest.toml` (Python 3.11+ `tomllib`; no network). |
| `systemd/namtor-daemon.socket` | Socket-activated PAM socket (`/run/namtor/auth.sock`, mode 0660, owner `root:namtor-auth`) |
| `systemd/namtor-daemon.service` | Hardened daemon unit (user `namtor`, groups `video tss`, no caps, `ProtectSystem=strict`) |
| `sysusers.d/namtor.conf` | Creates user `namtor` + group `namtor-auth`, adds `namtor` to `video`/`tss` |
| `tmpfiles.d/namtor.conf` | Creates `/var/lib/namtor` (model store) and `/run/namtor` (socket dir) |
| `uninstall.sh` | Reverses an install (removes every file the manifest declares). |
| `pam-preflight.sh` | Pre-install checks: root, target PAM file, pam_namtor.so built, daemon socket, namtor-auth group, DM user membership. Exits non-zero with a specific message if any FATAL check fails, BEFORE any PAM file is touched. |
| `pam-install.sh` | Transactional PAM integration installer. Inserts a marked `# namtor-begin`/`# namtor-end` block into the target PAM file. Never destructively edits stock lines. Backs up + checksums before editing; rolls back on any failure. Refuses unsafe ordering. **Not called during package install** — use the Settings app or run manually. |
| `pam-uninstall.sh` | Transactional PAM removal. Removes only the marked block; optionally restores from backup; verifies password login intact after removal. |
| `tests/test_pam_install.sh` | Test matrix for the PAM install/uninstall scripts. Runs without root using DESTDIR temp roots. 37 assertions across 8 scenarios. |

## Split packages

Nam-tor ships as two split packages on all three distros:

| Package | Arch | Fedora | Debian |
|---|---|---|---|
| Core | `namtor` | `namtor` | `namtor` |
| Desktop UI | `namtor-ui` | `namtor-ui` | `namtor-ui` |

The core package owns the daemon, worker, CLI, PAM module, bundled models,
systemd units, D-Bus service, polkit policy, lifecycle helper, SBOM, and
licence texts. It is headless-safe (no GTK runtime deps). The desktop
package owns only the UI files and depends on `namtor` with an exact
version pin.

Two predecessor packages are **obsoleted rather than merely dropped**, and
`namtor-ui` carries Arch `provides`/`conflicts`/`replaces`, Fedora
`Provides:`/`Obsoletes:` and Debian `Provides:`/`Replaces:`/`Breaks:`
entries naming both:

- `namtor-gnome` — the desktop package's own former name, shipped up to
  0.1.0-4 (Arch) / 0.1.0-3 (Fedora) / 0.1.0-2 (Debian). No package manager
  migrates a rename on its own, and both packages own exactly the same four
  files, so a leftover install **file-conflicts** with `namtor-ui`.
- `namtor-kde` — a Plasma 6 KCM in Qt6/QML, shipped up to 0.1.0 and removed
  when Nam-tor consolidated on one desktop-neutral GTK4 UI. It declared an
  exact version dependency on the core package, so a leftover install would
  **block core upgrades** on every package manager.

An obsoletion only fires on an upgrade to a NEWER version, so each recipe's
`pkgrel` / `Release:` / changelog version is bumped alongside the rename.
These entries stay until no supported upgrade path starts from a release
that shipped the old names. Shared directories are owned by core; desktop
packages own only their own files dropped into them (no dir-ownership
conflicts). See [`docs/evidence/public-release/20-arch-matrix.json`](../docs/evidence/public-release/20-arch-matrix.json),
[`21-fedora-matrix.json`](../docs/evidence/public-release/21-fedora-matrix.json),
and [`22-debian-matrix.json`](../docs/evidence/public-release/22-debian-matrix.json)
for the per-distro structure evidence.

Everything the core package executes is one file, `/usr/bin/namtor`, a
multi-call binary: `namtor daemon`, `namtor worker`, `namtor cli ...` and
`namtor emitter-off <device>`. `/usr/bin/namtor-cli` is a compatibility
symlink to it (the binary dispatches on argv[0]). The daemon, the worker and
the CLI all link ONNX Runtime and the recognition stack, so four executables
shipped three copies of those bytes; one ships 25 MB where four shipped 74 MB.

Two artifacts are deliberately **not** part of that file:

- `pam_namtor.so` — a cdylib that `sudo`/`gdm` dlopen into their own address
  space, with a 512000-byte budget and a CI gate proving it links no ML or
  image code (G5.1).
- `namtor-enroll-wizard` — merging it would link GTK4/libadwaita into the
  core binary, so a server could no longer install `namtor` alone for
  daemon + PAM + CLI without pulling GTK or Qt.

The worker is also still a separate **process**. The daemon re-execs
`/proc/self/exe` with the `worker` subcommand (falling back to
`NAMTOR_WORKER_BIN` when `/proc` is unavailable); the child runs as the same
user `namtor` and self-applies seccomp + landlock. Same file, separate
address space — the sandbox is the privilege boundary, not a UID drop, and
collapsing the worker into the daemon's process would delete the isolation
that keeps Nam-tor out of Howdy's authentication-bypass CVE class.

## The two manifests

### `install-manifest.toml` — DESTDIR source of truth

Every file Nam-tor installs is declared here with `dest`, `src` (relative to
the repo root), `mode`, `owner`, `group`, and `symlink`. Directories are
declared separately under `[[dirs]]`. The manifest is `schema_version`-ed so
packaging migrations are explicit. `stage.sh` reads it and produces a
deterministic file tree under an empty DESTDIR; running staging twice into two
empty roots yields identical trees (same paths, modes, content sha256) — proven
in [`docs/evidence/install-manifest.json`](../docs/evidence/install-manifest.json).

### `model-manifest.toml` — model provenance source of truth

For each deployed ONNX model (YuNet, SFace, MiniFASNet PAD) the manifest
declares:

- `id` — stable model id matching the on-disk dir `<models>/<id>/`
- `licence_url` + `licence_sha256` — the upstream licence text and its hash
- `redistribution_policy` — `redistributable` | `restricted`
- `target_arch` — `x86_64` | `aarch64` | `both`
- `tensor_contract` — input/output `shape`, `dtype`, `normalisation` (lets a
  consumer verify the model matches the expected interface without loading it;
  used for INT8/FP32 dispatch and model-substitution detection)
- `[[models.variants]]` — one row per quantisation (`quant`, `source_url`,
  `sha256`); INT8 and FP32 can coexist per model_id

The daemon loads this at startup
(`namtor_daemon::models::ModelManifest::parse`) and validates every required
model through `ModelFetcher::validate_against_manifest` before the worker
loads a single weight. Three gates, all fail-closed:

1. **Tampered** — the on-disk file's sha256 must equal the manifest variant's
   sha256. A mismatch blocks startup.
2. **Unaccepted** — for `restricted` redistribution models, an on-disk
   `licence.accepted` record (whose `licence_sha256` matches the manifest)
   must exist. Redistributable models (MIT, Apache-2.0, self-trained) admit
   without an acceptance record. The daemon checks the record but never
   writes it; the CLI or an explicit operator acceptance flow is the sole
   writer. Unaccepted blocks startup.
3. **Restricted** — `redistribution_policy = "restricted"` models require
   `ManifestGate { allow_restricted: true }` or they block.

All three bundled models (YuNet=MIT, SFace=Apache-2.0, MiniFASNet=Apache-2.0
self-trained) are `redistributable` and admit without an acceptance record.
No environment variable is used; the old env-var-based acceptance flow was
removed (Task 5) in favour of a typed admission policy driven by
`RedistributionPolicy`.

If all three gates pass for every required model, the daemon starts without
network access (valid offline cache). Signature verification (GPG/cosign over
the manifest itself) is task 6 — this manifest carries the fields signing
needs (`sha256`, `licence_sha256`) so task 6 only adds verification.

## Install

### Package install (Arch / Fedora / Debian)

Install the package with your distro's package manager (`pacman -U`,
`dnf install`, `apt install`). The package install hook does everything
needed to start the daemon:

- registers the `namtor` system user and `namtor-auth` group (sysusers)
- creates `/var/lib/namtor` and `/run/namtor` (tmpfiles)
- enables `namtor-daemon.socket` (socket-activated)
- routes D-Bus activation to `namtor-daemon.service`, the same hardened
  service the socket starts (the service need not be enabled at boot)
- validates that the bundled models, systemd units, D-Bus service, and
  PAM module are on disk (fails nonzero if any mandatory piece is missing)

**PAM services are OFF by default.** No PAM config is edited at install
time. To complete setup after install:

1. **Open the Nam-tor Settings app**.
2. **Enroll your face** through the enrollment wizard.
3. **Choose which PAM services to enable** (e.g. `gdm-password`) via the
   Settings toggle. The Settings app enables PAM services through the
   D-Bus `org.namtor.Manager2` interface (the app has unlocked the daemon once, with an administrator password, through polkit); it adds the
   display-manager user to `namtor-auth` and inserts the transactional
   `pam_namtor.so` block for you.

No CLI or root shell is needed for setup.

### Manual install from source (equivalent to the package)

```sh
# 1. Build and install the single multi-call binary
cargo build --release -p namtor
install -Dm755 target/release/namtor /usr/bin/namtor
ln -sf namtor /usr/bin/namtor-cli    # compatibility spelling

# 2. System units + drop-ins
install -Dm644 packaging/systemd/namtor-daemon.service /usr/lib/systemd/system/namtor-daemon.service
install -Dm644 packaging/systemd/namtor-daemon.socket  /usr/lib/systemd/system/namtor-daemon.socket
install -Dm644 packaging/sysusers.d/namtor.conf        /usr/lib/sysusers.d/namtor.conf
install -Dm644 packaging/tmpfiles.d/namtor.conf        /usr/lib/tmpfiles.d/namtor.conf

# 3. Create users, groups, and runtime directories
sudo systemd-sysusers /usr/lib/sysusers.d/namtor.conf
sudo systemd-tmpfiles --create /usr/lib/tmpfiles.d/namtor.conf

# 4. Enable the socket-activated daemon
sudo systemctl enable --now namtor-daemon.socket

# 5. Open the Nam-tor Settings app, enroll, and choose PAM targets.
#    Do NOT run pam-install.sh manually — the Settings app handles PAM
#    enabling through the D-Bus Manager2 interface.
```

## Verifying

```sh
systemctl status namtor-daemon.service
namtor-cli status
```

`namtor-cli status` should show `stream: closed` immediately after daemon
start (warm worker, cold camera — spec §5.5).

Both D-Bus clients and PAM socket clients activate **the same** systemd
service. Its `Requires=namtor-daemon.socket` supplies the pre-bound listener
with mode `0660`, owner `root:namtor-auth`. Do not grant the daemon write
access to `/run/namtor` or try to chown a self-bound socket to root: the
daemon is deliberately unprivileged. Direct execution without systemd is
a debugging mode and requires an explicitly writable `NAMTOR_SOCKET` path.

Because the service is not enabled at boot, **nothing runs until a client
asks for it**. The bus starts the daemon when a message is addressed to
`org.namtor.Manager`, and for no other reason. A client must therefore talk
to the daemon directly and read the bus's answer, never decide from
`ListNames` or `NameHasOwner` whether to try: both report "not running" for
a daemon that is merely waiting to be started, and a client that believes
them never starts it (#42 — the settings app did exactly that and showed the
daemon as unreachable after every install, boot and upgrade).
`cargo test -p namtor-client --test connect_activates_the_daemon` runs the
client's handshake against a private `dbus-daemon` with an activatable,
not-running stand-in and fails if the handshake does not start it. It needs
`dbus-daemon` on `PATH` and skips without it unless
`NAMTOR_REQUIRE_BUS_TESTS` is set, which CI does.

On Arch, `pre_install` establishes the system identities **before payload
extraction**. A running D-Bus broker can notice new policy files immediately,
before `post_install` or pacman's later sysusers hook. This avoids an initial
unknown-user parse without restarting the system bus. The regression test
`bash packaging/tests/test_dbus_activation.sh` checks activation delegation
and that the pre-install identities match `sysusers.d/namtor.conf`.

If an older install logged `NSS returned no entry for 'namtor'`, check the
current boot with `journalctl -u dbus-broker -b --grep=namtor`. An early
parse warning does not establish that a negative entry remained cached:
compare its time with the transaction's later `dbus-reload.hook`. Do not
restart the system bus just to clear historical warnings. A clean fresh-boot
journal remains a host verification step, not evidence supplied by the
packaging test.

## Determinism proof

```sh
# Stage twice into two empty roots and compare the trees
./packaging/stage.sh /tmp/dest1 <SRCDIR>
./packaging/stage.sh /tmp/dest2 <SRCDIR>
diff <(tree_snapshot /tmp/dest1) <(tree_snapshot /tmp/dest2)  # no output = identical
```

The comparison (paths, modes, content sha256) is recorded in
[`docs/evidence/install-manifest.json`](../docs/evidence/install-manifest.json).

## Security notes

- The worker runs as `namtor` (same user as the daemon) and self-applies
  seccomp + landlock. The sandbox denies all filesystem access, all network
  syscalls, `execve`, and `fork`/`clone` — so the worker cannot read
  templates, keys, or model files after the sandbox is applied, despite
  sharing the daemon's UID. There is no setuid binary in the package.
- The daemon (`namtor` user) is **not root** and has no capabilities
  (`CapabilityBoundingSet=` empty).
- `namtor-auth` group membership controls who may connect to the PAM socket.
  Add display-manager users (e.g. `gdm`) to it; do not add regular users.
- `SO_PEERCRED` is checked on every connection (spec §3.2); remote
  authentication (`PAM_RHOST` set) is always refused (spec §8.2).
- The model manifest gate is fail-closed: a tampered, unaccepted, or
  restricted model blocks daemon startup rather than degrading silently.

## Transactional PAM integration

The PAM stack is the single most safety-critical integration surface: a bad
edit can lock the user out of their own machine. `pam-install.sh`,
`pam-uninstall.sh`, and `pam-preflight.sh` implement a transactional install
protocol with backup, rollback, and refusal of unsafe ordering. The full
test matrix and evidence is in
[`docs/evidence/pam-install-matrix.md`](../docs/evidence/pam-install-matrix.md).

> **These scripts are NOT called during package installation.** PAM is
> default-off at install time. The standard flow is: open the Settings app,
> enroll, and choose PAM targets — the Settings app drives the D-Bus
> `org.namtor.Manager2` interface, which calls the same transactional
> engine. The shell scripts below are provided for manual or scripted use
> by operators who cannot use the Settings app (headless systems, recovery,
> automation).

### Safety guarantees

1. **Never destructively edit stock PAM files.** The installer inserts a
   marked block (`# namtor-begin` ... `# namtor-end`) containing
   `auth sufficient pam_namtor.so`. Stock lines are never deleted or
   reordered. The uninstaller removes only the marked block.
2. **Password preservation.** After install, the PAM file must still have a
   password-fallback auth line (pam_unix / pam_systemd_home / common-auth /
   system-auth / password-auth) BELOW the namtor block. The installer
   verifies this and refuses if the fallback would be lost. If
   `pam_namtor.so` returns `PAM_AUTHINFO_UNAVAIL` (daemon down, timeout,
   any error), the `sufficient` control means "this module is unavailable,
   fall through" — and password auth proceeds.
3. **Backup/rollback.** Before any edit, the target PAM file is backed up
   to `<file>.namtor.bak` with a sha256 checksum. If any step after the
   backup fails, the backup is restored. The checksum guards against a
   tampered backup being trusted for restore.
4. **Upgrade migration.** Re-running the installer on an already-installed
   system removes the old block and inserts the new one in place. The
   original backup is preserved (not overwritten) so the pre-namtor state
   is always recoverable. The result is byte-identical to the first install.
5. **Uninstall restoration.** The uninstaller removes only the marked block
   and verifies password login is intact. With `--restore-backup` it
   restores the file from the checksum-verified backup. With
   `--purge-backup` it cleans up the backup files after a successful
   removal.
6. **Unsafe ordering refused.** The installer refuses:
   - `auth required` / `auth requisite` / `auth [default=bad]` /
     `auth [default=die]` control fields — a daemon outage with `required`
     would lock users out (spec §8.3). Only `sufficient` or
     `[default=ignore]` are accepted.
   - Insertion after `pam_deny.so` — the block would be unreachable.
   - `pam_deny.so` between the block and the password fallback — the
     fall-through would hit `deny` before password.

### Preflight checks

`pam-preflight.sh` runs BEFORE any PAM file is touched. FATAL checks (exit
non-zero): not root (unless `DESTDIR` is set for testing), target PAM file
missing, `pam_namtor.so` not built/installed, no password-fallback auth line
in the target. SOFT checks (warn only): daemon socket not present, namtor-auth
group not created, display-manager user not in namtor-auth — these may
legitimately not hold yet during a first install.

### Install

```sh
# 1. Build and install pam_namtor.so (see install-manifest.toml / stage.sh)
cargo build --release -p namtor-pam
sudo install -Dm755 target/release/libpam_namtor.so /usr/lib/security/pam_namtor.so

# 2. Run preflight (optional — pam-install.sh runs it automatically)
sudo ./packaging/pam-preflight.sh

# 3. Install the PAM integration (default target: /etc/pam.d/gdm-password)
sudo ./packaging/pam-install.sh

# For a different target (e.g. Arch system-auth, Fedora password-auth):
sudo ./packaging/pam-install.sh --target /etc/pam.d/system-auth
```

The installer inserts:
```
# namtor-begin
auth sufficient pam_namtor.so
# namtor-end
```
before the first `auth` line in the target file.

### Uninstall

```sh
# Remove the marked block only (least destructive)
sudo ./packaging/pam-uninstall.sh

# Restore the original file from the checksum-verified backup
sudo ./packaging/pam-uninstall.sh --restore-backup

# Remove the block and purge the backup files
sudo ./packaging/pam-uninstall.sh --purge-backup

# Different target
sudo ./packaging/pam-uninstall.sh --target /etc/pam.d/system-auth
```

### Testing without root

All three scripts honour `DESTDIR` for testing against a fake root:

```sh
# Run the full test matrix (no root required)
bash packaging/tests/test_pam_install.sh
```

The test script builds fake PAM files (Arch-style, Fedora-style, pathological
deny-first, no-fallback) in `mktemp -d` roots, runs the installer/uninstaller
with `DESTDIR`, and verifies the file tree. 37 assertions across 8 scenarios:
install preserves fallback, uninstall restores original, broken module caught
by preflight, daemon failure leaves PAM intact (stack shape + source-level
fail-closed contract), upgrade idempotent, unsafe ordering refused, rollback
restores backup.
