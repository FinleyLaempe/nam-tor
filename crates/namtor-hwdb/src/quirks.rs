// SPDX-License-Identifier: Apache-2.0
//! Device quirks TOML schema and loader.
//!
//! One TOML file per device under `quirks/devices/`, keyed by `vid:pid`.
//! The schema mirrors the real TOML exactly (nested `[device]`/`[nodes]`/
//! `[emitter]`/`[emitter.strobe]`/`[meta]` sections) so the file is the
//! single source of truth and the struct is its typed projection.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::HwdbError;

/// Top-level device identifiers.
#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCfg {
    pub vid_pid: String,
    pub name: String,
    #[serde(default)]
    pub laptop: Option<String>,
    #[serde(default)]
    pub uvc_version: Option<String>,
}

/// USB interface numbers and the IR format GUID. Interface numbers, never
/// `/dev/videoN` — node numbering is allocation-order dependent.
#[derive(Debug, Clone, Deserialize)]
pub struct NodesCfg {
    pub ir_vc_interface: u8,
    pub ir_streaming: u8,
    #[serde(default)]
    pub rgb_vc_interface: Option<u8>,
    #[serde(default)]
    pub rgb_streaming: Option<u8>,
    pub ir_format_guid: String,
    #[serde(default)]
    pub ir_resolution: Option<String>,
    pub metadata_node: bool,
    pub depth: bool,
}

/// Emitter control method. Probing tier follows the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EmitterMethod {
    MsxuMode,
    Msxu,
    VendorXu,
    AlwaysOn,
    FirmwareStrobed,
    Unknown,
}

/// Strobe timing parameters measured under the active mode.
#[derive(Debug, Clone, Deserialize)]
pub struct StrobeCfg {
    #[serde(default)]
    pub pattern: Option<String>,
    #[serde(default)]
    pub duty_cycle: Option<f64>,
    #[serde(default)]
    pub illuminated_mean: Option<f64>,
    #[serde(default)]
    pub clean_mean: Option<f64>,
    #[serde(default)]
    pub persistent_across_streams: Option<bool>,
    #[serde(default)]
    pub persistent_across_suspend: Option<String>,
    #[serde(default)]
    pub settle_ms: u32,
    #[serde(default)]
    pub use_metadata: bool,
}

/// Emitter behaviour with no control applied.
#[derive(Debug, Clone, Deserialize)]
pub struct IdleCfg {
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub mean_luma: Option<f64>,
    #[serde(default)]
    pub alternation: Option<f64>,
}

/// When the daemon's watchdog forces the emitter off.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "LifecycleRaw")]
pub struct LifecycleCfg {
    /// The longest the emitter stays on with no frame being requested, in
    /// milliseconds. It does not limit a measurement that is reading frames.
    ///
    /// Written `max_on_ms` until issue #46, when it capped continuous
    /// on-time. A file that still uses that name is read as this; a file
    /// that carries both — so that an older daemon can read it too — is read
    /// by the new name.
    ///
    /// Kept as written. What a watchdog should run with is
    /// [`Self::idle_off_ms_in_range`].
    pub idle_off_ms: u32,
}

impl LifecycleCfg {
    /// Shortest idle limit a watchdog runs with, in milliseconds.
    ///
    /// A camera delivers nothing for a while after its emitter is switched
    /// on: the reference device's stream is blank for about 390 ms after the
    /// mode switch. With a limit below that, the first frame of a window
    /// could not arrive before the window ended, and the emitter would go
    /// off and on for as long as anything read from the camera (a written 0
    /// does exactly that).
    pub const IDLE_OFF_MS_MIN: u32 = 500;

    /// Longest idle limit a watchdog runs with, in milliseconds.
    ///
    /// The limit is how long an emitter nobody reads from stays lit — after
    /// a pipeline hung, in an open capture nobody uses — and 850 nm is
    /// invisible. A quirk can stretch the default fivefold and no further; a
    /// value in the minutes would be a watchdog in name only.
    pub const IDLE_OFF_MS_MAX: u32 = 10_000;

    /// [`Self::idle_off_ms`] brought into
    /// [`IDLE_OFF_MS_MIN`](Self::IDLE_OFF_MS_MIN)`..=`[`IDLE_OFF_MS_MAX`](Self::IDLE_OFF_MS_MAX).
    /// A caller that gets back another value than was written should say so
    /// in its log: the file asked for something it does not get.
    pub fn idle_off_ms_in_range(&self) -> u32 {
        self.idle_off_ms
            .clamp(Self::IDLE_OFF_MS_MIN, Self::IDLE_OFF_MS_MAX)
    }
}

/// `[emitter.lifecycle]` as it may be written: either spelling, or both.
#[derive(Deserialize)]
struct LifecycleRaw {
    idle_off_ms: Option<u32>,
    max_on_ms: Option<u32>,
}

impl TryFrom<LifecycleRaw> for LifecycleCfg {
    type Error = String;

    fn try_from(raw: LifecycleRaw) -> Result<Self, Self::Error> {
        raw.idle_off_ms
            .or(raw.max_on_ms)
            .map(|idle_off_ms| Self { idle_off_ms })
            .ok_or_else(|| "[emitter.lifecycle] needs idle_off_ms".to_string())
    }
}

/// Emitter control descriptor. `payload_on`/`payload_off` are hex strings in
/// the TOML, deserialised to byte vectors.
#[derive(Debug, Clone, Deserialize)]
pub struct EmitterCfg {
    pub method: EmitterMethod,
    #[serde(default)]
    pub guid: Option<String>,
    #[serde(default)]
    pub vc_interface: Option<u8>,
    #[serde(default)]
    pub unit: Option<u8>,
    #[serde(default)]
    pub selector: Option<u8>,
    #[serde(default)]
    pub length: Option<u8>,
    #[serde(deserialize_with = "deserialize_hex_payload")]
    pub payload_on: Vec<u8>,
    #[serde(deserialize_with = "deserialize_hex_payload")]
    pub payload_off: Vec<u8>,
    #[serde(default)]
    pub mode: Option<u8>,
    #[serde(default)]
    pub strobe: Option<StrobeCfg>,
    #[serde(default)]
    pub idle: Option<IdleCfg>,
    #[serde(default)]
    pub lifecycle: Option<LifecycleCfg>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExposureCfg {
    #[serde(default)]
    pub ae_hunts: Option<bool>,
    #[serde(default)]
    pub ae_affects: Option<String>,
    #[serde(default)]
    pub ae_settle_pairs: Option<u32>,
    #[serde(default)]
    pub requires_per_pair_norm: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BandwidthCfg {
    #[serde(default)]
    pub concurrent_ir_rgb: Option<bool>,
    #[serde(default)]
    pub ir_fps_solo: Option<f64>,
    #[serde(default)]
    pub ir_fps_concurrent: Option<f64>,
    #[serde(default)]
    pub rgb_fps_concurrent: Option<f64>,
    #[serde(default)]
    pub pair_ms_solo: Option<u32>,
    #[serde(default)]
    pub pair_ms_concurrent: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LatencyCfg {
    #[serde(default)]
    pub stream_open_ms_upper_bound: Option<u32>,
    #[serde(default)]
    pub per_frame_ms: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AccessCfg {
    #[serde(default)]
    pub requires_root: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpstreamCfg {
    #[serde(default)]
    pub msxu_metadata_available: Option<bool>,
    #[serde(default)]
    pub candidate_kernel_patch: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetaCfg {
    pub verified_by: String,
    pub verified_on: String,
    pub kernel: String,
    #[serde(default)]
    pub method_note: Option<String>,
}

/// One quirks entry, mirroring a single device TOML file.
#[derive(Debug, Clone, Deserialize)]
pub struct QuirksEntry {
    pub device: DeviceCfg,
    pub nodes: NodesCfg,
    pub emitter: EmitterCfg,
    #[serde(default)]
    pub exposure: Option<ExposureCfg>,
    #[serde(default)]
    pub bandwidth: Option<BandwidthCfg>,
    #[serde(default)]
    pub latency: Option<LatencyCfg>,
    #[serde(default)]
    pub access: Option<AccessCfg>,
    #[serde(default)]
    pub upstream: Option<UpstreamCfg>,
    pub meta: MetaCfg,
}

/// The loaded quirks database, keyed by `device.vid_pid` (e.g. `"3277:0018"`).
#[derive(Debug, Clone, Default)]
pub struct QuirksDb {
    pub entries: HashMap<String, QuirksEntry>,
}

impl QuirksDb {
    /// Looks up a quirks entry by VID/PID, optionally qualified by bcdDevice.
    ///
    /// Lookup order: with `bcd`, the key is `{vid:04x}:{pid:04x}:{bcd:04x}`;
    /// without, `{vid:04x}:{pid:04x}`. A bcd-qualified query never falls back
    /// to the unqualified key — a bcd mismatch is a different device.
    pub fn match_device(&self, vid: u16, pid: u16, bcd: Option<u16>) -> Option<&QuirksEntry> {
        let key = match bcd {
            Some(b) => format!("{vid:04x}:{pid:04x}:{b:04x}"),
            None => format!("{vid:04x}:{pid:04x}"),
        };
        self.entries.get(&key)
    }
}

/// Parses a `"vid:pid"` (or `"vid:pid:bcd"`) key into its VID/PID pair.
pub fn parse_vid_pid(s: &str) -> Option<(u16, u16)> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    let vid = u16::from_str_radix(parts[0], 16).ok()?;
    let pid = u16::from_str_radix(parts[1], 16).ok()?;
    Some((vid, pid))
}

/// Parses a hex payload string (`"01030200..."`) to bytes.
pub fn parse_hex_payload(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.is_empty() {
        return Some(Vec::new());
    }
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks(2) {
        let hex = std::str::from_utf8(chunk).ok()?;
        out.push(u8::from_str_radix(hex, 16).ok()?);
    }
    Some(out)
}

/// serde deserialiser for hex-encoded payload strings.
fn deserialize_hex_payload<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s: String = Deserialize::deserialize(deserializer)?;
    parse_hex_payload(&s).ok_or_else(|| serde::de::Error::custom("invalid hex payload"))
}

/// Loads every `*.toml` under `dir` (recursively) into a `QuirksDb`, keyed by
/// `device.vid_pid`. A malformed file surfaces as `HwdbError::Parse`.
pub fn load_quirks_dir(dir: &Path) -> Result<QuirksDb, HwdbError> {
    let mut files = Vec::new();
    collect_toml_files(dir, &mut files)?;
    files.sort();

    let mut entries = HashMap::new();
    for file in files {
        let text = fs::read_to_string(&file).map_err(HwdbError::from)?;
        let entry: QuirksEntry = toml::from_str(&text)
            .map_err(|e| HwdbError::Parse(format!("{}: {e}", file.display())))?;
        entries.insert(entry.device.vid_pid.clone(), entry);
    }
    Ok(QuirksDb { entries })
}

fn collect_toml_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), HwdbError> {
    let it = match fs::read_dir(dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HwdbError::from(e)),
    };
    for entry in it.flatten() {
        let path = entry.path();
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(HwdbError::from(e)),
        };
        if meta.is_dir() {
            collect_toml_files(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("toml") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_reference_quirks(dir: &Path) -> PathBuf {
        let src = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../quirks/devices/3277-0018.toml"
        );
        let dst = dir.join("3277-0018.toml");
        fs::copy(src, &dst).unwrap();
        dst
    }

    #[test]
    fn loads_the_reference_entry() {
        let tmp = tempfile::tempdir().unwrap();
        copy_reference_quirks(tmp.path());

        let db = load_quirks_dir(tmp.path()).expect("load failed");
        assert_eq!(db.entries.len(), 1);

        let entry = db.entries.get("3277:0018").expect("keyed by vid:pid");
        assert_eq!(entry.nodes.ir_streaming, 3);
        assert_eq!(entry.emitter.method, EmitterMethod::MsxuMode);
        assert_eq!(entry.emitter.mode, Some(2));
        assert_eq!(
            entry.emitter.payload_on,
            vec![0x01, 0x03, 0x02, 0, 0, 0, 0, 0, 0]
        );
        let strobe = entry.emitter.strobe.as_ref().expect("strobe section");
        assert_eq!(strobe.settle_ms, 6);
        assert!(strobe.use_metadata);
        assert_eq!(entry.meta.verified_by, "finley");
    }

    /// Issue #46: the reference camera's idle limit, under the key that says
    /// what it bounds.
    #[test]
    fn the_reference_entry_sets_the_idle_limit() {
        let tmp = tempfile::tempdir().unwrap();
        copy_reference_quirks(tmp.path());
        let text = fs::read_to_string(tmp.path().join("3277-0018.toml")).unwrap();
        assert!(
            text.contains("idle_off_ms") && !text.contains("max_on_ms"),
            "the shipped file must use the current key"
        );

        let db = load_quirks_dir(tmp.path()).expect("load failed");
        let entry = db.entries.get("3277:0018").expect("keyed by vid:pid");
        let lifecycle = entry.emitter.lifecycle.as_ref().expect("lifecycle section");
        assert_eq!(lifecycle.idle_off_ms, 2000);
    }

    /// A quirk file written before the key was renamed — a local override,
    /// or the copy an older package left behind — must still load.
    #[test]
    fn a_lifecycle_section_written_as_max_on_ms_is_still_read() {
        let text = "[device]\nvid_pid = \"1234:5678\"\nname = \"x\"\n\
             [nodes]\nir_vc_interface = 0\nir_streaming = 0\n\
             ir_format_guid = \"x\"\nmetadata_node = false\ndepth = false\n\
             [emitter]\nmethod = \"unknown\"\npayload_on = \"\"\npayload_off = \"\"\n\
             [emitter.lifecycle]\nmax_on_ms = 1500\n\
             [meta]\nverified_by = \"x\"\nverified_on = \"x\"\nkernel = \"x\"\n";
        let entry: QuirksEntry = toml::from_str(text).expect("valid entry");
        let lifecycle = entry.emitter.lifecycle.as_ref().expect("lifecycle section");
        assert_eq!(lifecycle.idle_off_ms, 1500);
    }

    fn entry_with_lifecycle(lifecycle: &str) -> Result<QuirksEntry, toml::de::Error> {
        toml::from_str(&format!(
            "[device]\nvid_pid = \"1234:5678\"\nname = \"x\"\n\
             [nodes]\nir_vc_interface = 0\nir_streaming = 0\n\
             ir_format_guid = \"x\"\nmetadata_node = false\ndepth = false\n\
             [emitter]\nmethod = \"unknown\"\npayload_on = \"\"\npayload_off = \"\"\n\
             [emitter.lifecycle]\n{lifecycle}\n\
             [meta]\nverified_by = \"x\"\nverified_on = \"x\"\nkernel = \"x\"\n"
        ))
    }

    /// A file that carries the new key and still has the old one — the
    /// obvious way to write a quirk that both an old and a new daemon can
    /// read — must load, and the new key decides. With a serde alias the two
    /// were the same field given twice, and the whole file was refused.
    #[test]
    fn a_lifecycle_section_with_both_spellings_loads_and_the_new_one_wins() {
        let entry = entry_with_lifecycle("idle_off_ms = 1500\nmax_on_ms = 2000")
            .expect("both spellings together must load");
        let lifecycle = entry.emitter.lifecycle.as_ref().expect("lifecycle section");
        assert_eq!(lifecycle.idle_off_ms, 1500);
    }

    /// Issue #58: the limit was taken as written. 0 ends every window before
    /// its first frame, a huge value never ends one.
    #[test]
    fn an_idle_limit_outside_the_range_is_brought_into_it() {
        let limit = |written: u32| LifecycleCfg {
            idle_off_ms: written,
        };
        assert_eq!(
            limit(0).idle_off_ms_in_range(),
            LifecycleCfg::IDLE_OFF_MS_MIN
        );
        assert_eq!(
            limit(u32::MAX).idle_off_ms_in_range(),
            LifecycleCfg::IDLE_OFF_MS_MAX
        );
        for written in [
            LifecycleCfg::IDLE_OFF_MS_MIN,
            2000,
            LifecycleCfg::IDLE_OFF_MS_MAX,
        ] {
            assert_eq!(limit(written).idle_off_ms_in_range(), written);
        }
        // What was written stays readable, so that the log can quote it.
        assert_eq!(limit(0).idle_off_ms, 0);
    }

    /// The file that ships must not be one the daemon has to correct.
    #[test]
    fn the_reference_entry_asks_for_an_idle_limit_within_the_range() {
        let tmp = tempfile::tempdir().unwrap();
        copy_reference_quirks(tmp.path());
        let db = load_quirks_dir(tmp.path()).expect("load failed");
        let lifecycle = db.entries["3277:0018"]
            .emitter
            .lifecycle
            .as_ref()
            .expect("lifecycle section");
        assert_eq!(lifecycle.idle_off_ms_in_range(), lifecycle.idle_off_ms);
    }

    /// A lifecycle section that sets neither is a mistake worth reporting,
    /// not a silent default.
    #[test]
    fn a_lifecycle_section_without_the_limit_is_refused() {
        assert!(entry_with_lifecycle("").is_err());
    }

    #[test]
    fn malformed_toml_is_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("bad.toml"), "this is = = not toml").unwrap();
        let err = load_quirks_dir(tmp.path()).unwrap_err();
        assert!(matches!(err, HwdbError::Parse(_)));
    }

    #[test]
    fn parse_hex_payload_round_trips() {
        assert_eq!(
            parse_hex_payload("010302000000000000"),
            Some(vec![0x01, 0x03, 0x02, 0, 0, 0, 0, 0, 0])
        );
        assert_eq!(parse_hex_payload(""), Some(Vec::new()));
        assert!(parse_hex_payload("abc").is_none(), "odd length is invalid");
    }

    fn empty_entry(vid_pid: &str) -> QuirksEntry {
        let text = format!(
            "[device]\nvid_pid = \"{vid_pid}\"\nname = \"x\"\n\
             [nodes]\nir_vc_interface = 0\nir_streaming = 0\n\
             ir_format_guid = \"x\"\nmetadata_node = false\ndepth = false\n\
             [emitter]\nmethod = \"unknown\"\npayload_on = \"\"\npayload_off = \"\"\n\
             [meta]\nverified_by = \"x\"\nverified_on = \"x\"\nkernel = \"x\"\n"
        );
        toml::from_str(&text).expect("valid entry")
    }

    #[test]
    fn matches_by_vid_pid_without_bcd() {
        let mut db = QuirksDb::default();
        db.entries
            .insert("3277:0018".into(), empty_entry("3277:0018"));
        db.entries
            .insert("1111:2222:0001".into(), empty_entry("1111:2222:0001"));

        let m = db.match_device(0x3277, 0x0018, None);
        assert!(m.is_some());
        assert_eq!(m.unwrap().device.vid_pid, "3277:0018");
    }

    #[test]
    fn matches_by_bcd_qualified_key() {
        let mut db = QuirksDb::default();
        db.entries
            .insert("1111:2222:0001".into(), empty_entry("1111:2222:0001"));

        assert!(db.match_device(0x1111, 0x2222, Some(0x0001)).is_some());
    }

    #[test]
    fn bcd_mismatch_returns_none_without_fallback() {
        let mut db = QuirksDb::default();
        db.entries
            .insert("1111:2222:0001".into(), empty_entry("1111:2222:0001"));

        assert!(db.match_device(0x1111, 0x2222, Some(0x0002)).is_none());
    }

    #[test]
    fn unknown_device_returns_none() {
        let db = QuirksDb::default();
        assert!(db.match_device(0x9999, 0x9999, None).is_none());
    }

    #[test]
    fn parse_vid_pid_handles_known_shapes() {
        assert_eq!(parse_vid_pid("3277:0018"), Some((0x3277, 0x0018)));
        assert_eq!(parse_vid_pid("3277:0018:0001"), Some((0x3277, 0x0018)));
        assert!(parse_vid_pid("bad").is_none());
        assert!(parse_vid_pid("3277").is_none());
        assert!(parse_vid_pid("zzzz:0018").is_none());
    }
}
