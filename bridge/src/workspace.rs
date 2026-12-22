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
//! or in the home folder, says nothing about where the person works). The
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
}
