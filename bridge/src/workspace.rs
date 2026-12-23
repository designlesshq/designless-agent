//! Which workspace a call comes from, carried to the server as a fact.
//!
//! The server keeps what was made for a workspace and answers it when a new
//! session starts there. It is told the workspace by a one-way fingerprint of
//! the folder the session runs in, never the folder itself:
//! `x-designless-workspace: v1.<64 hex>`.
//!
//! The fingerprint is an HMAC-SHA256 of the folder's canonical path, keyed by
//! 32 random bytes this Mac keeps in `~/.designless/workspace-key` and never
//! sends. A plain hash of a path can be confirmed by guessing the path
//! (`/Users/<name>/<a common folder>`), and would name the same folder alike
//! on every Mac; with a key only this Mac holds, the value says nothing about
//! the path and links nothing across machines.
//!
//! No header when there is no folder to name: the bridge cannot read its
//! folder or the key, or the folder is the filesystem root or holds the
//! bridge itself (a host that starts the bridge in the plugin's own folder,
//! or in the home folder, says nothing about where the person works), unless
//! that host itself names the folder it works in (`HostRoots` below). The
//! server reads a missing header as "unknown" and answers as before.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const HEADER: &str = "x-designless-workspace";
const KEY_LEN: usize = 32;
const LABEL: &[u8] = b"designless-workspace-v1\0";

pub fn key_path(home: &Path) -> PathBuf {
    home.join(".designless").join("workspace-key")
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(msg);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The header value for `folder` under `key`. The folder must already be
/// canonical; the caller decides whether it names a workspace.
pub fn value_for(key: &[u8], folder: &Path) -> String {
    let mut msg = LABEL.to_vec();
    msg.extend_from_slice(folder.as_os_str().as_encoded_bytes());
    format!("v1.{}", hex(&hmac_sha256(key, &msg)))
}

/// An unkeyed digest of `folder`, for a name that stays on this Mac only.
pub fn plain_digest(folder: &Path) -> String {
    let mut h = Sha256::new();
    h.update(LABEL);
    h.update(folder.as_os_str().as_encoded_bytes());
    hex(&h.finalize())
}

/// The canonical folder, or None when it names no workspace: the root, or a
/// folder that holds the bridge's own executable.
pub fn workspace_folder(folder: &Path, exe: Option<&Path>) -> Option<PathBuf> {
    let folder = std::fs::canonicalize(folder).ok()?;
    // The filesystem root has no parent and names no workspace.
    folder.parent()?;
    if let Some(exe) = exe.and_then(|e| std::fs::canonicalize(e).ok()) {
        if exe.starts_with(&folder) {
            return None;
        }
    }
    Some(folder)
}

fn read_key(path: &Path) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(KEY_LEN + 1);
    f.by_ref().take((KEY_LEN + 1) as u64).read_to_end(&mut buf).ok()?;
    (buf.len() == KEY_LEN).then_some(buf)
}

/// This Mac's key, made once. A new key is written whole to a private file
/// and then linked into place, so a second bridge starting at the same
/// moment either wins the link or reads the winner's key, never half of one.
/// A key file of the wrong size is left alone and sends no header.
pub fn machine_key(home: &Path) -> Option<Vec<u8>> {
    let path = key_path(home);
    if let Some(k) = read_key(&path) {
        return Some(k);
    }
    if path.exists() {
        return None;
    }
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent()?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).ok()?;
    let mut fresh = [0u8; KEY_LEN];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut fresh).ok()?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(".workspace-key.{}.{seq}", std::process::id()));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(&fresh).and_then(|_| f.sync_all()));
    let linked = written.and_then(|_| std::fs::hard_link(&tmp, &path));
    let _ = std::fs::remove_file(&tmp);
    match linked {
        Ok(()) => Some(fresh.to_vec()),
        Err(_) => read_key(&path),
    }
}

/// The value for a session in `folder` on a Mac whose home is `home`.
pub fn header_value_in(home: &Path, folder: &Path, exe: Option<&Path>) -> Option<String> {
    let folder = workspace_folder(folder, exe)?;
    let key = machine_key(home)?;
    Some(value_for(&key, &folder))
}

// ── what the server holds ───────────────────────────────────────────────────
//
// Decided once, where a compose answer comes back to the proxy: the call went
// up naming a workspace, and the server's answer carries the record it marks
// that workspace from. Only then does the server hold what was made there.
// Kept as its own mark, apart from the watcher's stamp (hooks/events.rs).

const WRITTEN_FRESH_MS: f64 = 14.0 * 86_400_000.0;

fn written_path(home: &Path, sent: &str) -> Option<PathBuf> {
    let hex = sent.strip_prefix("v1.")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then(|| home.join(".designless").join("workspace-written").join(hex))
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Is this frame a compose call?
pub fn is_compose(frame: &serde_json::Value) -> bool {
    frame.get("method").and_then(|m| m.as_str()) == Some("tools/call")
        && frame.pointer("/params/name").and_then(|n| n.as_str()).is_some_and(|n| n.ends_with("less_canvas_compose"))
}

/// Does the server's answer say it wrote something it marks a workspace
/// from? Not an error, no refusal in its text, and the read-back record of a
/// written document.
pub fn server_wrote(response: &serde_json::Value) -> bool {
    let Some(result) = response.get("result").filter(|r| r.is_object()) else { return false };
    if response.get("error").is_some_and(|e| !e.is_null())
        || result.get("isError").and_then(|v| v.as_bool()) == Some(true)
        || result.get("error").is_some_and(|e| !e.is_null() && e != &serde_json::Value::Bool(false))
    {
        return false;
    }
    let refused = result.get("content").and_then(|c| c.as_array()).is_some_and(|blocks| {
        blocks.iter().filter_map(|b| b.get("text").and_then(|t| t.as_str())).any(|t| {
            let t = t.to_ascii_lowercase();
            t.contains("nothing was written") || t.contains("manifest_conflict")
        })
    });
    !refused
        && result
            .pointer("/_meta/workspace_memory/artefact_id")
            .and_then(|a| a.as_str())
            .is_some_and(is_uuid)
}

/// After a compose answer: mark the workspace the call named, when the server
/// says it wrote. `sent` is the header value that call carried, if any.
pub fn after_compose(home: &Path, sent: Option<&str>, frame: &serde_json::Value, response: &serde_json::Value, now: f64) {
    let Some(path) = sent.and_then(|v| written_path(home, v)) else { return };
    if !is_compose(frame) || !server_wrote(response) {
        return;
    }
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
    }
    let _ = std::fs::write(&path, format!("{}\n", now as u64));
}

/// Does the server hold a record, written in the last two weeks, for the
/// workspace `value` names?
pub fn written_recently(home: &Path, value: &str, now: f64) -> bool {
    let Some(path) = written_path(home, value) else { return false };
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let Ok(at) = text.trim().parse::<f64>() else { return false };
    (0.0..=WRITTEN_FRESH_MS).contains(&(now - at))
}

/// After a compose answer in this bridge's own place.
pub fn after_compose_here(sent: Option<&str>, frame: &serde_json::Value, response: &serde_json::Value) {
    let Some((home, _)) = place() else { return };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(f64::NAN);
    after_compose(&home, sent, frame, response, now);
}

#[cfg(test)]
pub static TEST_PLACE: std::sync::Mutex<Option<(PathBuf, PathBuf)>> = std::sync::Mutex::new(None);

/// Where this bridge runs: the user's home and the folder the host started it
/// in. Tests name their own, so a test run never writes the real home.
fn place() -> Option<(PathBuf, PathBuf)> {
    #[cfg(test)]
    {
        return TEST_PLACE.lock().ok()?.clone();
    }
    #[allow(unreachable_code)]
    {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some((home, std::env::current_dir().ok()?))
    }
}

/// The value for this bridge's own session. Never fails.
pub fn header_value() -> Option<String> {
    let (home, folder) = place()?;
    let exe = std::env::current_exe().ok();
    header_value_in(&home, &folder, exe.as_deref())
}

// ── a host that starts the bridge outside the workspace ─────────────────────
//
// Some hosts start a plugin's server in the plugin's own folder (Cursor does),
// so the bridge's folder names nothing. MCP gives such a host its own way to
// say where it works: once the host has offered `roots` in its handshake, the
// server may ask it for them (`roots/list`). The bridge asks only when its own
// folder names no workspace and the host is Cursor, so every other host is
// answered exactly as before.
//
// A workspace is named only when it is certain. In order, the folder a call
// names is: the bridge's own folder (as above); else the one workspace the
// newest answer's roots name; else, only when roots were never asked for, the
// project folder in `CURSOR_PROJECT_DIR`, if Cursor set it; else none, and no
// header. So nothing is named while an ask is unanswered (a new ask forgets
// the folder the moment it goes out), when an answer is an error or names no
// workspace, or when its roots name two different workspaces. A root or folder
// names a workspace by the same rules as the bridge's own folder, and never
// when it is the home folder or a folder above it. The fingerprint is the same
// one a session started in that folder sends, and the path is never sent.
//
// Every answer to an ask of the bridge's own, the newest or an older one, late,
// repeated, an error or malformed, stops at the bridge: it carries the host's
// folders, and goes neither to the server nor back to the host.

/// The id the bridge's own `roots/list` asks go by, with a count after it.
const ROOTS_ASK: &str = "designless-bridge-roots-";

/// What the host has said about its roots.
#[derive(Debug, Default)]
pub struct HostRoots {
    /// The handshake offered roots.
    offered: bool,
    /// The id of the newest ask, until the host answers it.
    asked: Option<String>,
    asks: u64,
    /// The folder the last answer named, canonical.
    folder: Option<PathBuf>,
}

/// The local path a root names: a `file://` URI on this machine, or a bare
/// absolute path (one host has been seen answering so). Anything else is none.
fn root_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    if uri.starts_with('/') {
        return (!uri.contains('\0')).then(|| PathBuf::from(uri));
    }
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    if !rest.starts_with('/') || rest.contains(['?', '#']) {
        return None;
    }
    let raw = rest.as_bytes();
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'%' {
            let hex = raw.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            i += 3;
        } else {
            out.push(raw[i]);
            i += 1;
        }
    }
    (!out.contains(&0)).then(|| PathBuf::from(std::ffi::OsString::from_vec(out)))
}

/// The canonical folder `path` names as a workspace, or none: the rules for
/// the bridge's own folder, and never the home folder or one above it.
fn named_folder(path: &Path, home: &Path, exe: Option<&Path>) -> Option<PathBuf> {
    let home = std::fs::canonicalize(home).ok()?;
    workspace_folder(path, exe).filter(|f| !home.starts_with(f))
}

/// The one workspace the roots name. Roots that name none do not count; two
/// that name different workspaces name none, since which one a call is for is
/// not certain.
pub fn pick_root(roots: &serde_json::Value, home: &Path, exe: Option<&Path>) -> Option<PathBuf> {
    let mut named = roots
        .as_array()?
        .iter()
        .filter_map(|r| r.get("uri")?.as_str())
        .filter_map(root_path)
        .filter_map(|p| named_folder(&p, home, exe));
    let one = named.next()?;
    named.all(|other| other == one).then_some(one)
}

/// Is this frame a response to an ask of the bridge's own? A frame with no
/// method whose id carries the bridge's prefix, whatever else it holds.
fn is_own_answer(frame: &serde_json::Value) -> bool {
    frame.get("method").and_then(|m| m.as_str()).is_none()
        && frame.get("id").and_then(|i| i.as_str()).is_some_and(|i| i.starts_with(ROOTS_ASK))
}

impl HostRoots {
    /// A frame from the host, before anything else reads it. True when it is
    /// an answer to any ask of the bridge's own, which goes no further.
    pub fn took_answer(&mut self, frame: &serde_json::Value) -> bool {
        let exe = std::env::current_exe().ok();
        match place() {
            Some((home, _)) => self.took_answer_in(frame, &home, exe.as_deref()),
            None => self.took_answer_in(frame, Path::new(""), None),
        }
    }

    pub fn took_answer_in(&mut self, frame: &serde_json::Value, home: &Path, exe: Option<&Path>) -> bool {
        if frame.get("method").and_then(|m| m.as_str()) == Some("initialize") {
            self.offered = frame.pointer("/params/capabilities/roots").is_some_and(|r| r.is_object());
        }
        if !is_own_answer(frame) {
            return false;
        }
        // Only the newest ask's first answer may name the folder.
        if self.asked.is_some() && frame.get("id").and_then(|i| i.as_str()) == self.asked.as_deref() {
            self.asked = None;
            self.folder = frame.pointer("/result/roots").and_then(|r| pick_root(r, home, exe));
        }
        true
    }

    /// After a frame from the host went up: the ask to write back to the host,
    /// when one is due. Asked once the host says the session is initialized,
    /// and again when it says its roots changed; only of Cursor, and never
    /// while the bridge's own folder names the workspace. The folder is
    /// forgotten the moment a new ask goes out.
    pub fn ask(&mut self, frame: &serde_json::Value, harness: &str, own_folder_names: bool) -> Option<serde_json::Value> {
        let method = frame.get("method").and_then(|m| m.as_str())?;
        if !self.offered || own_folder_names || harness != "cursor" || frame.get("id").is_some_and(|i| !i.is_null()) {
            return None;
        }
        if !matches!(method, "notifications/initialized" | "notifications/roots/list_changed") {
            return None;
        }
        self.asks += 1;
        let id = format!("{ROOTS_ASK}{}", self.asks);
        self.asked = Some(id.clone());
        self.folder = None;
        Some(serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": "roots/list" }))
    }

    /// The folder this host's roots name, or, when roots were never asked
    /// for, the project folder Cursor set in the environment, as a workspace
    /// on a Mac whose home is `home`.
    pub fn folder_in(&self, home: &Path, exe: Option<&Path>, harness: &str, project_dir: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
        if self.asks > 0 {
            return self.folder.clone().filter(|_| self.asked.is_none());
        }
        let dir = project_dir.filter(|_| harness == "cursor").filter(|d| !d.is_empty())?;
        let dir = Path::new(dir);
        dir.is_absolute().then(|| named_folder(dir, home, exe)).flatten()
    }

    /// The value for a call when the bridge's own folder names nothing.
    pub fn header_value_in(&self, home: &Path, exe: Option<&Path>, harness: &str, project_dir: Option<&std::ffi::OsStr>) -> Option<String> {
        let folder = self.folder_in(home, exe, harness, project_dir)?;
        let key = machine_key(home)?;
        Some(value_for(&key, &folder))
    }

    /// The same, in this bridge's own place. Never fails.
    pub fn header_value(&self, harness: &str) -> Option<String> {
        let (home, _) = place()?;
        let exe = std::env::current_exe().ok();
        self.header_value_in(&home, exe.as_deref(), harness, std::env::var_os("CURSOR_PROJECT_DIR").as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("bridge-ws-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::canonicalize(&p).unwrap()
    }

    #[test]
    fn hmac_matches_the_published_test_vector() {
        // RFC 4231, test case 2.
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(hex(&mac), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }

    #[test]
    fn the_same_folder_under_the_same_key_is_the_same_workspace() {
        let key = [7u8; KEY_LEN];
        let a = value_for(&key, Path::new("/Users/someone/Clients/Acme"));
        assert_eq!(a, value_for(&key, Path::new("/Users/someone/Clients/Acme")));
        assert!(a.starts_with("v1.") && a.len() == 3 + 64, "{a}");
        assert!(a[3..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn another_folder_or_another_mac_is_another_workspace() {
        let one = [7u8; KEY_LEN];
        let two = [8u8; KEY_LEN];
        let p = Path::new("/Users/someone/Clients/Acme");
        assert_ne!(value_for(&one, p), value_for(&one, Path::new("/Users/someone/Clients/Acme2")));
        assert_ne!(value_for(&one, p), value_for(&two, p), "the same folder on two Macs must not link");
    }

    #[test]
    fn the_value_never_carries_the_path() {
        let v = value_for(&[1u8; KEY_LEN], Path::new("/Users/someone/Clients/Acme"));
        for part in ["Users", "someone", "Clients", "Acme", "/"] {
            assert!(!v.contains(part), "{v} carries {part}");
        }
    }

    #[test]
    fn a_link_to_a_folder_is_that_folder() {
        let base = scratch("link");
        let real = base.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let home = scratch("link-home");
        assert_eq!(header_value_in(&home, &link, None), header_value_in(&home, &real, None));
        assert!(header_value_in(&home, &real, None).is_some());
    }

    #[test]
    fn the_root_or_a_folder_holding_the_bridge_names_no_workspace() {
        assert_eq!(workspace_folder(Path::new("/"), None), None);
        let plugin = scratch("plugin");
        let exe = plugin.join("bin").join("bridge");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(workspace_folder(&plugin, Some(&exe)), None, "the plugin's own folder");
        let home = plugin.parent().unwrap();
        assert_eq!(workspace_folder(home, Some(&exe)), None, "a folder above the bridge");
        let work = scratch("work");
        assert_eq!(workspace_folder(&work, Some(&exe)), Some(work.clone()));
        assert_eq!(workspace_folder(&work.join("absent"), Some(&exe)), None, "a folder that does not exist");
    }

    #[test]
    fn the_key_is_made_once_private_and_kept() {
        let home = scratch("key-home");
        let first = machine_key(&home).expect("a key is made");
        assert_eq!(first.len(), KEY_LEN);
        assert_eq!(machine_key(&home), Some(first.clone()), "the same key on the next call");
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(key_path(&home)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let leftovers: Vec<_> = std::fs::read_dir(home.join(".designless")).unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert_eq!(leftovers, vec!["workspace-key".to_string()], "no temporary file is left");
    }

    #[test]
    fn a_damaged_key_is_left_alone_and_sends_nothing() {
        let home = scratch("bad-key");
        std::fs::create_dir_all(home.join(".designless")).unwrap();
        std::fs::write(key_path(&home), b"short").unwrap();
        let work = scratch("bad-key-work");
        assert_eq!(header_value_in(&home, &work, None), None);
        assert_eq!(std::fs::read(key_path(&home)).unwrap(), b"short", "never overwritten");
    }

    #[test]
    fn only_a_compose_the_server_wrote_marks_the_workspace_it_named() {
        let home = scratch("written");
        let sent = value_for(&[3u8; KEY_LEN], Path::new("/Users/someone/Clients/Acme"));
        let compose = serde_json::json!({"method":"tools/call","params":{"name":"less_canvas_compose"}});
        let wrote = serde_json::json!({"result":{"content":[],"_meta":{"workspace_memory":{"artefact_id":"11111111-2222-4333-8444-555555555555"}}}});
        let now = 1_000_000_000_000.0;
        let other = serde_json::json!({"method":"tools/call","params":{"name":"less_canvas_status"}});
        after_compose(&home, Some(&sent), &other, &wrote, now);
        after_compose(&home, None, &compose, &wrote, now);
        after_compose(&home, Some(&sent), &compose, &serde_json::json!({"error":{"code":-1}}), now);
        after_compose(&home, Some(&sent), &compose, &serde_json::json!({"result":{"content":[]}}), now);
        assert!(!written_recently(&home, &sent, now), "no mark without the header, a compose and a written record");
        after_compose(&home, Some(&sent), &compose, &wrote, now);
        assert!(written_recently(&home, &sent, now));
        assert!(!written_recently(&home, &sent, now + 15.0 * 86_400_000.0), "two weeks, as the server's memory");
        assert!(!written_recently(&home, "v1.zz", now));
    }

    #[test]
    fn many_bridges_starting_at_once_agree_on_one_key() {
        let home = scratch("race");
        let keys: Vec<_> = (0..8)
            .map(|_| { let h = home.clone(); std::thread::spawn(move || machine_key(&h)) })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        let first = keys[0].clone().expect("a key");
        assert!(keys.iter().all(|k| k.as_ref() == Some(&first)));
    }

    // ── a host that names its roots ──

    fn cursor_init() -> serde_json::Value {
        serde_json::json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"roots":{"listChanged":false}},"clientInfo":{"name":"Cursor","version":"3.1"}}})
    }
    fn initialized() -> serde_json::Value {
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    }
    fn file_uri(p: &Path) -> String {
        let mut s = String::from("file://");
        for b in p.as_os_str().as_encoded_bytes() {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' => s.push(*b as char),
                _ => s.push_str(&format!("%{b:02X}")),
            }
        }
        s
    }
    /// The host's roots, answered to the ask `ask` made.
    fn answered(roots: &mut HostRoots, ask: &serde_json::Value, list: serde_json::Value, home: &Path, exe: Option<&Path>) {
        let answer = serde_json::json!({"jsonrpc":"2.0","id":ask["id"],"result":{"roots":list}});
        assert!(roots.took_answer_in(&answer, home, exe), "the answer to the bridge's own ask is taken");
    }

    #[test]
    fn a_root_the_host_names_is_the_same_workspace_as_a_session_started_there() {
        let home = scratch("roots-home");
        let work = scratch("roots-Acme Studio");
        let mut roots = HostRoots::default();
        assert!(!roots.took_answer_in(&cursor_init(), &home, None));
        let ask = roots.ask(&initialized(), "cursor", false).expect("asked once initialized");
        assert_eq!(ask["method"], "roots/list");
        assert!(ask["id"].as_str().is_some_and(|i| i.starts_with(ROOTS_ASK)), "{ask}");
        answered(&mut roots, &ask, serde_json::json!([{"uri": file_uri(&work), "name": "Acme"}]), &home, None);
        let from_roots = roots.header_value_in(&home, None, "cursor", None).expect("the root names the workspace");
        assert_eq!(Some(from_roots.clone()), header_value_in(&home, &work, None), "the same fingerprint as a session started there");
        assert!(!from_roots.contains("Acme"));
        // A bare absolute path, as one host answers, names the same folder.
        let mut bare = HostRoots::default();
        bare.took_answer_in(&cursor_init(), &home, None);
        let ask = bare.ask(&initialized(), "cursor", false).unwrap();
        answered(&mut bare, &ask, serde_json::json!([{"uri": work.to_str().unwrap()}]), &home, None);
        assert_eq!(bare.header_value_in(&home, None, "cursor", None), Some(from_roots));
    }

    #[test]
    fn no_roots_no_offer_or_no_answer_sends_no_header() {
        let home = scratch("roots-none-home");
        // No roots offered: never asked.
        let mut quiet = HostRoots::default();
        let mut init = cursor_init();
        init["params"]["capabilities"] = serde_json::json!({});
        quiet.took_answer_in(&init, &home, None);
        assert_eq!(quiet.ask(&initialized(), "cursor", false), None);
        assert_eq!(quiet.header_value_in(&home, None, "cursor", None), None);
        // Offered, asked, not yet answered; then an error; then an empty list.
        let mut roots = HostRoots::default();
        roots.took_answer_in(&cursor_init(), &home, None);
        let ask = roots.ask(&initialized(), "cursor", false).unwrap();
        assert_eq!(roots.header_value_in(&home, None, "cursor", None), None, "unanswered");
        let other = serde_json::json!({"jsonrpc":"2.0","id":"someone-else","result":{"roots":[]}});
        assert!(!roots.took_answer_in(&other, &home, None), "an answer to another ask is not the bridge's");
        assert!(roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":ask["id"],"error":{"code":-32601,"message":"no"}}), &home, None));
        assert_eq!(roots.header_value_in(&home, None, "cursor", None), None, "an error");
        assert!(roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":ask["id"],"result":{}}), &home, None), "a repeated answer is still the bridge's own, and goes no further");
        assert_eq!(roots.header_value_in(&home, None, "cursor", None), None);
        let ask = roots.ask(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}), "cursor", false).expect("asked again when the roots change");
        answered(&mut roots, &ask, serde_json::json!([]), &home, None);
        assert_eq!(roots.header_value_in(&home, None, "cursor", None), None, "no roots");
        // Never on a request, or any other notification.
        assert_eq!(roots.ask(&serde_json::json!({"jsonrpc":"2.0","id":3,"method":"notifications/initialized"}), "cursor", false), None);
        assert_eq!(roots.ask(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/cancelled"}), "cursor", false), None);
    }

    #[test]
    fn the_home_folder_the_plugin_folder_or_anything_not_a_local_folder_names_nothing() {
        let base = scratch("roots-rules");
        let home = base.join("home");
        let plugin = home.join(".cursor").join("plugins").join("designless");
        let exe = plugin.join("bin").join("bridge");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"").unwrap();
        let elsewhere = scratch("roots-rules-work");
        for (uri, why) in [
            (file_uri(&home), "the home folder"),
            (file_uri(&base), "a folder above the home folder"),
            ("file:///".to_string(), "the root"),
            (file_uri(&plugin), "the plugin's own folder"),
            (file_uri(&plugin.join("bin")), "a folder holding the bridge"),
            (file_uri(&elsewhere.join("absent")), "a folder that does not exist"),
            (format!("file://elsewhere.example{}", elsewhere.display()), "another machine"),
            ("https://example.com/project".to_string(), "not a file"),
            ("relative/folder".to_string(), "not absolute"),
            ("d:\\ProjectB".to_string(), "not a path on this Mac"),
            (format!("{}%00", file_uri(&elsewhere)), "a NUL"),
            (format!("{}?x", file_uri(&elsewhere)), "a query"),
            (format!("{}%G0", file_uri(&elsewhere)), "a broken escape"),
        ] {
            assert_eq!(pick_root(&serde_json::json!([{ "uri": uri }]), &home, Some(&exe)), None, "{why}: {uri}");
        }
        assert_eq!(pick_root(&serde_json::json!([{ "uri": file_uri(&elsewhere) }]), &home, Some(&exe)), Some(elsewhere.clone()));
        assert_eq!(pick_root(&serde_json::json!({"uri": "x"}), &home, Some(&exe)), None, "not a list");
        // The project folder Cursor may set: the same rules, and for Cursor only.
        let roots = HostRoots::default();
        assert_eq!(roots.folder_in(&home, Some(&exe), "cursor", Some(home.as_os_str())), None, "the home folder");
        assert_eq!(roots.folder_in(&home, Some(&exe), "cursor", Some(plugin.as_os_str())), None, "the plugin's folder");
        assert_eq!(roots.folder_in(&home, Some(&exe), "cursor", Some(std::ffi::OsStr::new("rel"))), None, "not absolute");
        assert_eq!(roots.folder_in(&home, Some(&exe), "cursor", Some(std::ffi::OsStr::new(""))), None);
        assert_eq!(roots.folder_in(&home, Some(&exe), "cursor", Some(elsewhere.as_os_str())), Some(elsewhere.clone()));
        assert_eq!(roots.folder_in(&home, Some(&exe), "codex", Some(elsewhere.as_os_str())), None, "Cursor's variable, read for Cursor only");
        assert_eq!(roots.folder_in(&home, Some(&exe), "claude-code", Some(elsewhere.as_os_str())), None);
    }

    #[test]
    fn several_roots_naming_different_workspaces_name_none() {
        let base = scratch("roots-many");
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let (a, b) = (scratch("roots-many-a"), scratch("roots-many-b"));
        let link = base.join("link-to-a");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let list = |xs: &[&Path]| serde_json::Value::Array(xs.iter().map(|p| serde_json::json!({ "uri": file_uri(p) })).collect());
        assert_eq!(pick_root(&list(&[&a, &b]), &home, None), None, "two workspaces: which one is not certain");
        assert_eq!(pick_root(&list(&[&b, &a]), &home, None), None, "in either order");
        assert_eq!(pick_root(&list(&[&a, &a]), &home, None), Some(a.clone()), "the same folder twice is one workspace");
        assert_eq!(pick_root(&list(&[&a, &link]), &home, None), Some(a.clone()), "a link to it is the same folder");
        assert_eq!(pick_root(&list(&[&home, &b.join("absent"), &a]), &home, None), Some(a.clone()), "roots that name nothing do not count");
        // And the project folder in the environment never fills in for them.
        let mut roots = HostRoots::default();
        roots.took_answer_in(&cursor_init(), &home, None);
        let ask = roots.ask(&initialized(), "cursor", false).unwrap();
        answered(&mut roots, &ask, list(&[&a, &b]), &home, None);
        assert_eq!(roots.folder_in(&home, None, "cursor", Some(b.as_os_str())), None);
    }

    #[test]
    fn only_the_newest_ask_is_answered_and_every_answer_is_the_bridges_own() {
        let home = scratch("roots-late-home");
        let (a, b) = (scratch("roots-late-a"), scratch("roots-late-b"));
        let one = |p: &Path| serde_json::json!([{ "uri": file_uri(p) }]);
        let mut roots = HostRoots::default();
        roots.took_answer_in(&cursor_init(), &home, None);
        let first = roots.ask(&initialized(), "cursor", false).unwrap();
        answered(&mut roots, &first, one(&a), &home, None);
        assert_eq!(roots.folder_in(&home, None, "cursor", None), Some(a.clone()));
        // The roots change: the folder is unknown the moment the new ask goes out.
        let changed = serde_json::json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"});
        let second = roots.ask(&changed, "cursor", false).unwrap();
        assert_ne!(first["id"], second["id"]);
        assert_eq!(roots.folder_in(&home, None, "cursor", None), None, "a call between the ask and its answer names nothing");
        let third = roots.ask(&changed, "cursor", false).unwrap();
        // The older asks answer late: taken, and they set nothing.
        answered(&mut roots, &second, one(&b), &home, None);
        answered(&mut roots, &first, one(&b), &home, None);
        assert_eq!(roots.folder_in(&home, None, "cursor", None), None, "only the newest answer sets the folder");
        answered(&mut roots, &third, one(&b), &home, None);
        assert_eq!(roots.folder_in(&home, None, "cursor", None), Some(b.clone()));
        // Repeated, error, malformed: all the bridge's own, none forwarded, none moves the folder.
        for late in [
            serde_json::json!({"jsonrpc":"2.0","id":third["id"],"result":{"roots":one(&a)}}),
            serde_json::json!({"jsonrpc":"2.0","id":first["id"],"error":{"code":-32603,"message":"late"}}),
            serde_json::json!({"id":second["id"]}),
            serde_json::json!({"jsonrpc":"2.0","id":"designless-bridge-roots-99","result":"not an object"}),
            serde_json::json!({"jsonrpc":"2.0","id":"designless-bridge-roots-","method":null,"result":{"roots":one(&a)}}),
        ] {
            assert!(roots.took_answer_in(&late, &home, None), "{late}");
            assert_eq!(roots.folder_in(&home, None, "cursor", None), Some(b.clone()), "{late}");
        }
        // A host's own request, or a reply to an id that is not the bridge's, is not taken.
        assert!(!roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":"designless-bridge-roots-1","method":"ping"}), &home, None));
        assert!(!roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":7,"result":{}}), &home, None));
    }

    #[test]
    fn the_project_folder_in_the_environment_never_fills_in_for_an_ask() {
        let home = scratch("roots-env-home");
        let work = scratch("roots-env-work");
        let env = Some(work.as_os_str());
        // Roots never offered: the environment names the folder.
        let mut quiet = HostRoots::default();
        let mut init = cursor_init();
        init["params"]["capabilities"] = serde_json::json!({});
        quiet.took_answer_in(&init, &home, None);
        assert_eq!(quiet.ask(&initialized(), "cursor", false), None);
        assert_eq!(quiet.folder_in(&home, None, "cursor", env), Some(work.clone()));
        // Asked: not while unanswered, not after an error, not after an empty list.
        let mut roots = HostRoots::default();
        roots.took_answer_in(&cursor_init(), &home, None);
        let ask = roots.ask(&initialized(), "cursor", false).unwrap();
        assert_eq!(roots.folder_in(&home, None, "cursor", env), None, "unanswered");
        assert!(roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":ask["id"],"error":{"code":-32601,"message":"no"}}), &home, None));
        assert_eq!(roots.folder_in(&home, None, "cursor", env), None, "an error");
        let ask = roots.ask(&serde_json::json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed"}), "cursor", false).unwrap();
        answered(&mut roots, &ask, serde_json::json!([]), &home, None);
        assert_eq!(roots.folder_in(&home, None, "cursor", env), None, "no roots");
    }

    #[test]
    fn no_host_but_cursor_and_no_bridge_with_a_folder_of_its_own_is_ever_asked() {
        let home = scratch("roots-cc-home");
        let mut roots = HostRoots::default();
        let mut init = cursor_init();
        init["params"]["clientInfo"]["name"] = "claude-code".into();
        roots.took_answer_in(&init, &home, None);
        assert_eq!(roots.ask(&initialized(), "claude-code", false), None, "Claude Code is answered as before");
        for other in ["codex", "unknown", "gemini", "windsurf", ""] {
            assert_eq!(roots.ask(&initialized(), other, false), None, "{other} is answered as before");
        }
        assert_eq!(roots.ask(&initialized(), "cursor", true), None, "the bridge's own folder already names it");
        // A response in the bridge's own name with no ask out still goes no further, and names nothing.
        let work = scratch("roots-cc-work");
        assert!(roots.took_answer_in(&serde_json::json!({"jsonrpc":"2.0","id":"designless-bridge-roots-1","result":{"roots":[{"uri": file_uri(&work)}]}}), &home, None));
        assert_eq!(roots.folder_in(&home, None, "cursor", None), None);
    }
}
