//! The bridge names who is speaking (2026-09-23).
//!
//! Every upstream frame carries two headers the server turns into one actor:
//! `x-designless-harness`, the harness the MCP handshake announced (Claude
//! Code, Codex, Cursor, …) normalised to a slug with its version, and
//! `x-designless-actor`, an eight-hex id for this bridge process. Identity
//! comes from the transport, not from what an agent writes in a prompt: the
//! harness is read off the `initialize` frame's `clientInfo`, the id is
//! derived once per process, and neither can be set by a tool call.
//! `DESIGNLESS_HARNESS` overrides the handshake for a harness that announces
//! itself vaguely (the same variable the launcher may set per host).
//!
//! A third header, `x-designless-session`, names the conversation (2026-10-14):
//! the host session the agent is working in, which outlives a bridge restart
//! and ends when the conversation does. Each host says it its own way: Claude
//! Code puts it in its MCP servers' environment, Codex on every tool call.
//! Claude Code's terminal app can move on to another conversation without
//! restarting this server (a clear, a resume), and then its session-start
//! hook leaves the new conversation's name for this bridge
//! (`host_session.rs`), which `wire_session` prefers to the environment's.
//! Only a short hash of it travels (`session_label`), so the id itself never
//! leaves this machine. The canvas watcher and the hooks name their own
//! session the same way (`own_session_name`), so they can tell a request the
//! server holds for this session from one it holds for another. They are
//! given the host's id for the session and match it against what each host
//! sets for the commands it starts: Claude Code sets `CLAUDE_CODE_SESSION_ID`,
//! Codex sets `CODEX_SESSION_ID` and `CODEX_THREAD_ID`. A Codex run started
//! from inside Claude Code inherits Claude Code's variables, so a variable
//! being present is not enough: the id it carries has to be this one.

use crate::host_session::{self, Host};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// A slug the server paints as a colour: claude-code, codex, cursor, gemini, windsurf, unknown.
    pub harness: String,
    /// The harness's own version string, when the handshake carried one.
    pub version: Option<String>,
    /// Eight hex characters, stable for this process.
    pub actor: String,
    /// The host session this bridge serves, as `session_label` names it, once the host has said.
    pub session: Option<String>,
    /// The process that started this bridge, for a session named by Claude
    /// Code's environment: where a later conversation's name is looked up.
    pub host: Option<Host>,
    /// Whether Codex itself has named its session on a tool call. Only that is
    /// evidence enough to name an unknown client Codex; a session named on any
    /// other frame still travels as the session, as it always has.
    pub codex_called: bool,
}

/// The name a host session goes by on the wire: the host, a colon, and the
/// first eight hex of a SHA-256 of the host's own session id. Hashed rather
/// than cut, because some hosts begin their ids with a timestamp, so two
/// sessions started within a minute would share a prefix. The watcher derives
/// the same name from the id it is given. Anything that does not look like an
/// id names nothing.
pub fn session_label(host: &str, session_id: &str) -> Option<String> {
    let id = session_id.trim();
    if id.is_empty() || id.len() > 128 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    let digest = Sha256::digest(id.as_bytes());
    let hash: String = digest.iter().take(4).map(|b| format!("{b:02x}")).collect();
    Some(format!("{host}:{hash}"))
}

/// Claude Code sets its session id in the environment of every MCP server it
/// starts. In the desktop app a cleared conversation starts a new server with
/// the new id. The terminal app keeps this server across a clear, so this is
/// the conversation the server started in, and `Identity::wire_session` says
/// which one is open now.
pub fn session_from_env() -> Option<String> {
    std::env::var("CLAUDE_CODE_SESSION_ID").ok().and_then(|id| session_label("claude", &id))
}

/// Codex gives its MCP servers no session in the environment, but names it on
/// every tool call, in the turn metadata.
pub fn session_from_frame(frame: &Value) -> Option<String> {
    let id = frame.pointer("/params/_meta/x-codex-turn-metadata/session_id")?.as_str()?;
    session_label("codex", id)
}

/// Whether a frame is a complete MCP tool call request, every field it reads
/// checked: `jsonrpc` is "2.0"; `method` is "tools/call"; `id` is a string or
/// an integer, as JSON-RPC requires of a request; `params` is an object whose
/// `name` is a non-empty string and whose `arguments`, when present, is an
/// object, or JSON text on a call the file route reads as its own
/// (`attached_file::call`), which takes its arguments either way. This check
/// names the harness only: routing and the session are decided as before. A notification, or a frame missing or misshaping any of these,
/// is not Codex calling a tool. (The session id in `_meta` is read and
/// checked by `session_from_frame`.)
pub fn is_tool_call_request(frame: &Value) -> bool {
    let id_ok = frame.get("id").is_some_and(|id| id.is_string() || id.is_i64() || id.is_u64());
    let Some(params) = frame.get("params").and_then(Value::as_object) else {
        return false;
    };
    frame.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && frame.get("method").and_then(Value::as_str) == Some("tools/call")
        && id_ok
        && params.get("name").and_then(Value::as_str).is_some_and(|n| !n.is_empty())
        && params.get("arguments").is_none_or(|a| a.is_object() || (a.is_string() && crate::attached_file::call(frame).is_some()))
}

/// The host whose session `session_id` is, read from the variables a process
/// was started with. The id itself decides first: Claude Code's
/// `CLAUDE_CODE_SESSION_ID` carrying it names Claude Code, and Codex's
/// `CODEX_SESSION_ID` or `CODEX_THREAD_ID` carrying it names Codex. Failing
/// that, any `CODEX_` variable names Codex, for a Codex command that has its
/// markers but not its id; a Claude Code id that is some other session's
/// does not stand in its way, since a Codex run started from Claude Code
/// inherits one. With neither, nothing is named: a Claude Code id that is
/// not this one says only that this is not that session.
pub fn host_named_by<I, K, V>(vars: I, session_id: &str) -> Option<&'static str>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let id = session_id.trim();
    let (mut claude, mut codex) = (false, false);
    for (name, value) in vars {
        let name = name.as_ref();
        claude |= name == "CLAUDE_CODE_SESSION_ID" && !id.is_empty() && value.as_ref().trim() == id;
        // Codex's own id variables are among its CODEX_ variables, so a Codex
        // id that carries this one names Codex here too.
        codex |= name.starts_with("CODEX_");
    }
    if claude {
        Some("claude")
    } else if codex {
        Some("codex")
    } else {
        None
    }
}

/// The host whose session `session_id` is, from this process's environment.
pub fn host_from_env(session_id: &str) -> Option<&'static str> {
    host_named_by(std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())), session_id)
}

/// The name the server knows this process's session by, given the host's own
/// id for it: the same name the bridge sends for that session, so a request
/// the server holds for it can be told apart from one held for another. None
/// when the host does not say who it is.
pub fn own_session_name(session_id: &str) -> Option<String> {
    session_label(host_from_env(session_id)?, session_id)
}

/// The slug a harness name maps to. Case and punctuation are the harness's
/// business; the server keys colours on the slug.
pub fn harness_slug(name: &str) -> String {
    let s: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let s = s.trim_matches('-');
    for known in ["claude-code", "codex", "cursor", "gemini", "windsurf"] {
        if s == known || s.starts_with(known) {
            return known.to_string();
        }
    }
    if s.contains("claude") {
        return "claude-code".to_string();
    }
    if s.contains("codex") {
        return "codex".to_string();
    }
    if s.contains("cursor") {
        return "cursor".to_string();
    }
    "unknown".to_string()
}

/// The harness the `initialize` frame announces, or None for any other frame.
pub fn harness_from_initialize(frame: &Value) -> Option<(String, Option<String>)> {
    if frame.get("method").and_then(Value::as_str) != Some("initialize") {
        return None;
    }
    let info = frame.get("params")?.get("clientInfo")?;
    let name = info.get("name").and_then(Value::as_str)?;
    let version = info.get("version").and_then(Value::as_str).map(|v| v.chars().take(32).collect());
    Some((harness_slug(name), version))
}

/// Eight hex characters for this process: a hash of the machine's name, the
/// process id and the moment it started. Never a secret, never a person.
pub fn process_actor_id(host: &str, pid: u32, started_unix_ms: u128) -> String {
    let mut h = Sha256::new();
    h.update(host.as_bytes());
    h.update(pid.to_le_bytes());
    h.update(started_unix_ms.to_le_bytes());
    let digest = h.finalize();
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

impl Identity {
    /// Detected once at startup: the id now, the harness from the environment
    /// (or unknown until the handshake names it).
    pub fn detect() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .or_else(hostname_fallback)
            .unwrap_or_else(|| "host".to_string());
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let actor = process_actor_id(&host, std::process::id(), started);
        let harness = std::env::var("DESIGNLESS_HARNESS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(|v| harness_slug(&v))
            .unwrap_or_else(|| "unknown".to_string());
        let session = session_from_env();
        let host = session.as_ref().and_then(|_| host_session::bridge_host());
        Self { harness, version: None, actor, session, host, codex_called: false }
    }

    /// The conversation to name on the wire now. A Claude Code session can
    /// move on inside the same host (a clear, a resume): the name that host's
    /// session-start hook left for it wins over the one this bridge started
    /// with. Any other session, or no name left, is sent as it is.
    pub fn wire_session(&self) -> Option<String> {
        self.wire_session_in(host_session::home().as_deref())
    }

    pub fn wire_session_in(&self, home: Option<&Path>) -> Option<String> {
        let session = self.session.as_deref()?;
        if session.starts_with("claude:") {
            if let (Some(home), Some(host)) = (home, self.host) {
                if let Some(now) = host_session::read(home, host) {
                    return Some(now);
                }
            }
        }
        Some(session.to_string())
    }

    /// The handshake names the harness, unless the environment already did. A
    /// tool call may name the session. A Claude Code session id this bridge
    /// inherited is not the session of another host that started it.
    pub fn learn_from(&mut self, frame: &Value) {
        if let Some(session) = session_from_frame(frame) {
            self.session = Some(session);
            // Any frame names the session; only a whole tool call request is
            // evidence of who is speaking.
            self.codex_called |= is_tool_call_request(frame);
        }
        let pinned = std::env::var("DESIGNLESS_HARNESS").ok().filter(|v| !v.trim().is_empty()).is_some();
        if !pinned {
            if let Some((harness, version)) = harness_from_initialize(frame) {
                self.harness = harness;
                self.version = version;
            }
        }
        let inherited = self.session.as_deref().is_some_and(|s| s.starts_with("claude:"));
        if inherited && self.harness != "claude-code" && self.harness != "unknown" {
            self.session = None;
            self.host = None;
        }
    }

    /// `claude-code/2.3.1`, or `claude-code` when no version was announced.
    pub fn harness_header(&self) -> String {
        host_session::harness_header_in(self, host_session::env_vars())
    }
}

fn hostname_fallback() -> Option<String> {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_harness_name_becomes_the_slug_the_server_paints() {
        assert_eq!(harness_slug("claude-code"), "claude-code");
        assert_eq!(harness_slug("Claude Code"), "claude-code");
        assert_eq!(harness_slug("claude-desktop"), "claude-code");
        assert_eq!(harness_slug("codex-cli"), "codex");
        assert_eq!(harness_slug("Cursor"), "cursor");
        assert_eq!(harness_slug("gemini-cli"), "gemini");
        assert_eq!(harness_slug("emacs-mcp"), "unknown");
        assert_eq!(harness_slug(""), "unknown");
    }

    #[test]
    fn the_initialize_frame_names_the_harness_and_no_other_frame_does() {
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "clientInfo": { "name": "claude-code", "version": "2.3.1" } } });
        assert_eq!(harness_from_initialize(&init), Some(("claude-code".to_string(), Some("2.3.1".to_string()))));
        let call = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "less_canvas_compose", "arguments": {} } });
        assert_eq!(harness_from_initialize(&call), None);
        let bare = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
        assert_eq!(harness_from_initialize(&bare), None);
    }

    #[test]
    fn the_process_id_is_eight_hex_stable_for_the_same_inputs_and_different_for_another_process() {
        let a = process_actor_id("m5.local", 4242, 1_700_000_000_000);
        assert_eq!(a.len(), 8);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(a, process_actor_id("m5.local", 4242, 1_700_000_000_000));
        assert_ne!(a, process_actor_id("m5.local", 4243, 1_700_000_000_000));
    }

    #[test]
    fn the_identity_learns_the_harness_from_the_handshake_and_says_it_with_its_version() {
        let mut id = Identity { harness: "unknown".into(), version: None, actor: "ab12cd34".into(), session: None, host: None, codex_called: false };
        id.learn_from(&json!({ "method": "initialize", "params": { "clientInfo": { "name": "Codex", "version": "0.9.0" } } }));
        assert_eq!(id.harness, "codex");
        assert_eq!(id.harness_header(), "codex/0.9.0");
        let bare = Identity { harness: "cursor".into(), version: None, actor: "ab12cd34".into(), session: None, host: None, codex_called: false };
        assert_eq!(bare.harness_header(), "cursor");
    }

    #[test]
    fn a_session_is_named_by_its_host_and_a_short_hash_of_its_id() {
        let a = session_label("claude", "3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f").unwrap();
        assert!(a.starts_with("claude:"), "{a}");
        let hash = &a["claude:".len()..];
        assert_eq!(hash.len(), 8);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(Some(a.clone()), session_label("claude", " 3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f "), "the same id always has the same name");
        assert!(!a.contains("3f2c9a10"), "the id itself does not travel");
        // Ids that begin with a timestamp still get different names.
        let one = session_label("codex", "0190abcd-0000-7000-8000-000000000001").unwrap();
        let two = session_label("codex", "0190abcd-1111-7000-8000-000000000002").unwrap();
        assert_ne!(one, two);
        for bad in ["", "   ", "has space", "semi;colon", &"x".repeat(129)] {
            assert_eq!(session_label("claude", bad), None, "{bad:?}");
        }
    }

    #[test]
    fn codex_names_the_session_on_every_tool_call_and_nowhere_else() {
        let call = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {
            "name": "less_canvas_ops", "arguments": {},
            "_meta": { "callId": "exec-1", "x-codex-turn-metadata": { "session_id": "0190abcd-0000-7000-8000-000000000001", "turn_id": "t" } } } });
        assert_eq!(session_from_frame(&call), session_label("codex", "0190abcd-0000-7000-8000-000000000001"));
        let claude_call = json!({ "method": "tools/call", "params": { "name": "x", "_meta": { "claudecode/toolUseId": "toolu_1", "progressToken": 2 } } });
        assert_eq!(session_from_frame(&claude_call), None);
        assert_eq!(session_from_frame(&json!({ "method": "tools/list" })), None);
    }

    #[test]
    fn the_identity_keeps_the_latest_session_a_tool_call_names() {
        let mut id = Identity { harness: "unknown".into(), version: None, actor: "ab12cd34".into(), session: None, host: None, codex_called: false };
        id.learn_from(&json!({ "method": "initialize", "params": { "clientInfo": { "name": "codex-mcp-client", "version": "0.162.0" } } }));
        assert_eq!(id.session, None, "Codex has said nothing about its session yet");
        let turn = |sid: &str| json!({ "method": "tools/call", "params": { "_meta": { "x-codex-turn-metadata": { "session_id": sid } } } });
        id.learn_from(&turn("0190abcd-0000-7000-8000-000000000001"));
        assert_eq!(id.session, session_label("codex", "0190abcd-0000-7000-8000-000000000001"));
        id.learn_from(&json!({ "method": "tools/list" }));
        assert_eq!(id.session, session_label("codex", "0190abcd-0000-7000-8000-000000000001"), "a later frame without one keeps it");
        id.learn_from(&turn("0190abce-2222-7000-8000-000000000003"));
        assert_eq!(id.session, session_label("codex", "0190abce-2222-7000-8000-000000000003"));
    }

    #[test]
    fn only_a_codex_tool_call_request_is_evidence_and_every_frame_still_names_the_session() {
        const SID: &str = "0190abcd-0000-7000-8000-000000000001";
        let codex = session_label("codex", SID);
        let fresh = || Identity { harness: "unknown".into(), version: None, actor: "bef60331".into(), session: None, host: None, codex_called: false };
        let meta = json!({ "x-codex-turn-metadata": { "session_id": SID } });
        // A notification shaped like a tool call: no id, or a null one.
        for frame in [
            json!({ "jsonrpc": "2.0", "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": null, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": { "_meta": meta } }),
            // Ids JSON-RPC does not allow: only a string or an integer names a request.
            json!({ "jsonrpc": "2.0", "id": false, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": true, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 1.5, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": {}, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": [3], "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            // Every other field a tool call request needs, one missing or wrong at a time.
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": 5, "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "x", "arguments": "x", "_meta": meta } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": { "name": "x", "arguments": [1], "_meta": meta } }),
            json!({ "jsonrpc": "1.0", "id": 3, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
            json!({ "id": 3, "method": "tools/call", "params": { "name": "x", "_meta": meta } }),
        ] {
            let mut id = fresh();
            id.learn_from(&frame);
            assert_eq!(id.session, codex, "the session is named, as on every frame: {frame}");
            assert!(!id.codex_called, "not evidence: {frame}");
        }
        // JSON text arguments count only on a call the file route reads as its own.
        let file = json!({ "action": "card_file", "local_file": "/tmp/crew.xlsx" }).to_string();
        let mut id = fresh();
        id.learn_from(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "less_job", "arguments": file, "_meta": meta } }));
        assert!(id.codex_called, "the file route's own call, arguments as JSON text");
        for args in [json!("{}"), json!("{\"action\":\"card_file\"}"), json!("not json"), json!("[1]"), json!("\"x\"")] {
            let mut id = fresh();
            id.learn_from(&json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": { "name": "less_job", "arguments": args, "_meta": meta } }));
            assert!(!id.codex_called, "JSON text the file route does not take: {args}");
        }
        for request_id in [json!(3), json!(-3), json!(u64::MAX), json!("call-3")] {
            let mut id = fresh();
            id.learn_from(&json!({ "jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": { "name": "x", "_meta": meta } }));
            assert_eq!(id.session, codex);
            assert!(id.codex_called, "a tool call request is evidence");
            let mut id = fresh();
            id.learn_from(&json!({ "jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": { "name": "x", "arguments": {}, "_meta": meta } }));
            assert_eq!(id.session, codex);
            assert!(id.codex_called, "a tool call request is evidence");
        }
    }

    #[test]
    fn the_host_is_named_by_the_variable_that_carries_the_session_id() {
        const ID: &str = "0f0e0d0c-0b0a-4908-8706-050403020100";
        const PARENT: &str = "3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f";
        let named = |v: &[(&str, &str)]| host_named_by(v.iter().copied(), ID);
        // Claude Code alone.
        assert_eq!(named(&[("HOME", "/h"), ("CLAUDE_CODE_SESSION_ID", ID)]), Some("claude"));
        assert_eq!(named(&[("CLAUDE_CODE_SESSION_ID", format!(" {ID}\n").as_str())]), Some("claude"), "trimmed");
        // Codex alone, by either of its ids.
        assert_eq!(named(&[("HOME", "/h"), ("CODEX_SESSION_ID", ID)]), Some("codex"));
        assert_eq!(named(&[("CODEX_THREAD_ID", ID)]), Some("codex"));
        // Codex started from inside Claude Code: the inherited Claude Code id is another session's.
        assert_eq!(named(&[("CLAUDE_CODE_SESSION_ID", PARENT), ("CLAUDECODE", "1"), ("CODEX_SESSION_ID", ID), ("CODEX_THREAD_ID", ID)]), Some("codex"));
        // Claude Code with a Codex setting left in a shell profile.
        assert_eq!(named(&[("CODEX_HOME", "/h/.codex"), ("CLAUDE_CODE_SESSION_ID", ID)]), Some("claude"));
        assert_eq!(named(&[("CLAUDE_CODE_SESSION_ID", ID), ("CODEX_HOME", "/h/.codex")]), Some("claude"));
        // A Codex command with its markers but not its id, alone or under an inherited Claude Code id.
        assert_eq!(named(&[("CODEX_SANDBOX", "seatbelt")]), Some("codex"));
        assert_eq!(named(&[("CLAUDE_CODE_SESSION_ID", PARENT), ("CODEX_SANDBOX", "seatbelt")]), Some("codex"));
        assert_eq!(named(&[("CLAUDE_CODE_SESSION_ID", "  "), ("CODEX_SANDBOX", "seatbelt")]), Some("codex"));
        // A Claude Code id that is another session's, and nothing else: not that session, so no name.
        assert_eq!(named(&[("HOME", "/h"), ("CLAUDE_CODE_SESSION_ID", PARENT)]), None);
        // Nothing set, or nothing that is a host's.
        for none in [&[][..], &[("HOME", "/h")], &[("CLAUDE_PID", "4242")], &[("MY_CODEX_HOME", "/x")], &[("codex_home", "/x")], &[("CLAUDE_CODE_SESSION_ID", "")]] {
            assert_eq!(named(none), None, "{none:?}");
        }
        // An empty id matches no variable, not even an empty one.
        assert_eq!(host_named_by([("CLAUDE_CODE_SESSION_ID", "")], ""), None);
        // The name is the one the bridge sends for the same session.
        let host = named(&[("CLAUDE_CODE_SESSION_ID", ID)]).unwrap();
        assert_eq!(session_label(host, ID), session_label("claude", ID));
    }

    #[test]
    fn a_claude_session_inherited_by_another_host_is_dropped_and_kept_by_claude_code() {
        let inherited = session_label("claude", "3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f");
        let mut codex = Identity { harness: "unknown".into(), version: None, actor: "ab12cd34".into(), session: inherited.clone(), host: None, codex_called: false };
        codex.learn_from(&json!({ "method": "initialize", "params": { "clientInfo": { "name": "codex-mcp-client" } } }));
        assert_eq!(codex.session, None, "a Codex run started from a Claude Code shell is not that Claude session");
        let mut claude = Identity { harness: "unknown".into(), version: None, actor: "ab12cd34".into(), session: inherited.clone(), host: None, codex_called: false };
        claude.learn_from(&json!({ "method": "initialize", "params": { "clientInfo": { "name": "claude-code", "version": "2.1.295" } } }));
        assert_eq!(claude.session, inherited);
    }

    #[test]
    fn a_claude_session_names_the_conversation_its_host_moved_on_to() {
        let home = std::env::temp_dir().join(format!("identity-wire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let host = Host { pid: 4242, started: (1_700_000_000, 5) };
        let started_in = session_label("claude", "3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f");
        let now_in = session_label("claude", "0f0e0d0c-0b0a-4908-8706-050403020100").unwrap();
        let mut id = Identity { harness: "claude-code".into(), version: None, actor: "ab12cd34".into(), session: started_in.clone(), host: Some(host), codex_called: false };
        assert_eq!(id.wire_session_in(Some(&home)), started_in, "nothing left: the name it started with");
        host_session::write(&home, host, &now_in, 1).unwrap();
        assert_eq!(id.wire_session_in(Some(&home)), Some(now_in.clone()), "after a clear: the conversation now open");
        assert_eq!(id.wire_session_in(None), started_in, "no home, nothing to read");
        // A name left for another process with the same id is not this host's.
        id.host = Some(Host { pid: 4242, started: (1_700_000_000, 6) });
        assert_eq!(id.wire_session_in(Some(&home)), started_in);
        id.host = Some(host);
        // A Codex session is named on every call; a file never overrides it.
        let codex = session_label("codex", "0190abcd-0000-7000-8000-000000000001");
        let c = Identity { harness: "codex".into(), version: None, actor: "ab12cd34".into(), session: codex.clone(), host: Some(host), codex_called: false };
        assert_eq!(c.wire_session_in(Some(&home)), codex);
        // A Claude session dropped because another host started this bridge stays unnamed.
        let mut inherited = Identity { harness: "unknown".into(), version: None, actor: "ab12cd34".into(), session: started_in.clone(), host: Some(host), codex_called: false };
        inherited.learn_from(&json!({ "method": "initialize", "params": { "clientInfo": { "name": "codex-mcp-client" } } }));
        assert_eq!(inherited.wire_session_in(Some(&home)), None);
        assert_eq!(inherited.host, None);
        let _ = std::fs::remove_dir_all(&home);
    }
}
