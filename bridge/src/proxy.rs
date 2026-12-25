//! MCP frame forwarding from stdio to the remote HTTP MCP endpoint.
//!
//! For each frame received from Claude Code over stdin:
//!   1. Ask the AuthProvider for a current Bearer.
//!   2. POST the frame to `https://mcp.designless.app/mcp` with the Bearer.
//!   3. Stream the response back to stdout.
//!
//! Auth errors are translated into JSON-RPC error responses so Claude Code's
//! `/mcp` panel surfaces a useful recovery hint rather than a generic stdio
//! crash.

use crate::attached_file;
use crate::auth::AuthProvider;
use crate::canvas_open;
use crate::error::{BridgeError, BridgeResult};
use crate::integrity::Integrity;
use crate::mcp::{FrameReader, FrameWriter};
use crate::look;
use crate::measure;
use crate::picture;
use anyhow::Result;
use reqwest::Client;
use serde_json::{json, Value};

/// Upstream MCP endpoint. Compile-time constant for now; environment override
/// supported for testing via `DESIGNLESS_MCP_URL`.
const DEFAULT_UPSTREAM: &str = "https://mcp.designless.app/mcp";
/// The session body store a picked picture is stored in (picture.rs).
/// Environment override `DESIGNLESS_EDITOR_URL`, as the upstream has one.
const DEFAULT_EDITOR: &str = "https://api.designless.app/functions/v1/less-editor";

pub async fn serve_stdio(auth: Box<dyn AuthProvider + Send + Sync>) -> Result<()> {
    let upstream = std::env::var("DESIGNLESS_MCP_URL").unwrap_or_else(|_| DEFAULT_UPSTREAM.into());
    let editor = std::env::var("DESIGNLESS_EDITOR_URL").unwrap_or_else(|_| DEFAULT_EDITOR.into());
    let client = Client::builder()
        .user_agent(format!(
            "designless-mcp-bridge/{}",
            env!("CARGO_PKG_VERSION")
        ))
        // Reasonable per-request timeout for MCP tool calls (some are slow).
        .timeout(std::time::Duration::from_secs(120))
        .build()?;

    let mut reader = FrameReader::new();
    let mut writer = FrameWriter::new();

    // Attestation identity for the integrity fence. Recomputed per frame in
    // post_once; None only when the tree layout is unrecognizable (dev builds
    // run from cargo target dirs), in which case no header is sent and the
    // server treats the client as legacy.
    let integrity = Integrity::detect();
    // Who is speaking (identity.rs): the harness from the handshake, the
    // process from its own start. Both ride every frame as headers.
    let mut identity = crate::identity::Identity::detect();

    tracing::info!(upstream = %upstream, attesting = integrity.is_some(), actor = %identity.actor, "proxy ready");

    // What the host says about where it works, for a host that starts the
    // bridge outside its workspace (workspace.rs).
    let mut roots = crate::workspace::HostRoots::default();

    while let Some(frame) = reader.read_frame().await? {
        // The host's answer to the bridge's own ask for its roots goes no further.
        if roots.took_answer(&frame) {
            continue;
        }
        let id = frame.get("id").cloned();
        let integrity = integrity.as_ref();
        identity.learn_from(&frame);
        let identity = &identity;
        // JSON-RPC notifications (no `id`) must never receive a response. The MCP
        // Streamable HTTP server answers them with 202 Accepted + empty body;
        // forward fire-and-forget and emit nothing. Emitting a frame here — in
        // particular the spurious {"error", id:null} from failing to decode that
        // empty 202 body — is an unsolicited response a strict client rejects,
        // failing the connect handshake right after `notifications/initialized`.
        let is_notification = matches!(id, None | Some(Value::Null));
        // A picture the agent picks from disk is stored here first, and the
        // call goes up carrying the pointer (picture.rs). Anything that
        // cannot be prepared goes up as it came.
        let frame = with_stored_picture(&client, &editor, &*auth, &frame).await;
        // A dry run is measured by the app on this machine (measure.rs): the
        // render goes to the app, the numbers go to the server, and the
        // server's second answer is the agent's. Any other frame goes up once.
        // A file the person attached is carried as bytes, and the answer is the
        // server's (attached_file.rs).
        // Which workspace this frame names (workspace.rs), read once, so what
        // is decided after the answer is what was sent.
        let own = crate::workspace::header_value();
        let own_folder_names = own.is_some();
        let workspace = own.or_else(|| roots.header_value(&identity.harness));
        let workspace = workspace.as_deref();
        let result = if let Some(answer) = attached_file::answer(&client, &editor, &*auth, identity, &frame).await {
            answer
        } else if measure::dry_run_compose(&frame) {
            forward_measured(&client, &upstream, &*auth, integrity, identity, workspace, &frame).await
        } else {
            forward(&client, &upstream, &*auth, integrity, identity, workspace, &frame).await
        };
        // Once the host says the session is ready, or that its roots changed,
        // the bridge may ask it where it works.
        if let Some(ask) = roots.ask(&frame, &identity.harness, own_folder_names) {
            writer.write_frame(&ask).await?;
        }
        if is_notification {
            if let Err(e) = result {
                tracing::debug!(error = %e, "notification upstream result ignored");
            }
            continue;
        }
        let response = match result {
            Ok(v) => {
                crate::workspace::after_compose_here(workspace, &frame, &v);
                v
            }
            Err(e) => error_response(id, &e),
        };
        // A canvas the answer offers is opened here, outside any sandbox the
        // agent's shell runs in (canvas_open.rs). Before look.rs, which drops
        // the bridge's key.
        let response = canvas_open::opened(response).await;
        // Pages a series check wants looked at come from the app on this
        // machine, as pictures in the same answer (look.rs).
        let response = look::shown(response).await;
        writer.write_frame(&response).await?;
    }

    tracing::info!("stdin EOF — exiting cleanly");
    Ok(())
}

/// Single attempt: fetch a current Bearer and POST the frame upstream.
/// The dry run, measured by the app: up once for the render, over IPC for
/// the numbers, up again for the verdict. Whatever cannot happen leaves the
/// first answer standing, without the bridge's key, and that answer already
/// says the layout was not measured.
async fn forward_measured(
    client: &Client,
    upstream: &str,
    auth: &(dyn AuthProvider + Send + Sync),
    integrity: Option<&Integrity>,
    identity: &crate::identity::Identity,
    workspace: Option<&str>,
    frame: &Value,
) -> BridgeResult<Value> {
    let first = forward(client, upstream, auth, integrity, identity, workspace, &measure::asking_for_the_render(frame)).await?;
    let Some((html, page)) = measure::render_in(&first) else {
        return Ok(measure::without_bridge(&first));
    };
    let Some((page, slides, ms)) = measure::measured_by_the_app(&html, &page).await else {
        return Ok(measure::without_bridge(&first));
    };
    tracing::info!(ms, "layout measured by the app; the verdict is asked for");
    match forward(client, upstream, auth, integrity, identity, workspace, &measure::carrying_the_measure(frame, &page, &slides, ms)).await {
        Ok(second) => Ok(measure::without_bridge(&second)),
        Err(e) => {
            tracing::info!(error = %e, "the verdict did not answer; the unmeasured dry run stands");
            Ok(measure::without_bridge(&first))
        }
    }
}

/// The region the server-bound calls land in (2026-09-21). Edge functions run
/// where the caller is; the database is in Sydney (ap-southeast-2), and every
/// database round trip from a function elsewhere crossed that gap, serial,
/// on every call. Supabase's regional invocation (`x-region`) runs the
/// function beside the database instead: one longer hop in, every database
/// call local. `DESIGNLESS_EDGE_REGION` overrides; empty sends no header.
pub const DATABASE_REGION: &str = "ap-southeast-2";
pub fn edge_region() -> String {
    std::env::var("DESIGNLESS_EDGE_REGION").unwrap_or_else(|_| DATABASE_REGION.to_string())
}

async fn post_once(
    client: &Client,
    upstream: &str,
    auth: &(dyn AuthProvider + Send + Sync),
    integrity: Option<&Integrity>,
    identity: &crate::identity::Identity,
    workspace: Option<&str>,
    frame: &Value,
) -> BridgeResult<reqwest::Response> {
    let bearer = auth.bearer_or_refresh().await?;
    // Per-frame attestation: the tree is re-hashed for every call, so an edit
    // mid-session is caught on the agent's next server-bound action — the
    // tightest fence that exists for local files.
    let mut req = client
        .post(upstream)
        .bearer_auth(&bearer)
        .header("content-type", "application/json")
        .header("x-region", edge_region())
        // Who is speaking (identity.rs): the server paints each actor as itself.
        .header("x-designless-harness", identity.harness_header())
        .header("x-designless-actor", identity.actor.as_str());
    // Which conversation (identity.rs), once the host has said, as it stands
    // now: a clear in the host may have moved it on (host_session.rs).
    if let Some(session) = identity.wire_session() {
        req = req.header("x-designless-session", session);
    }
    if let Some(integrity) = integrity {
        req = req.header("x-designless-plugin-integrity", integrity.header_value());
    }
    // What this Mac can do (machine.rs), read fresh so a change is carried on
    // the next call. A fact only; the server decides what it means.
    if let Some(machine) = crate::machine::header_value() {
        req = req.header(crate::machine::HEADER, machine);
    }
    // Which workspace (workspace.rs): a one-way fingerprint of the folder,
    // never the folder. A fact only; the server decides what it means.
    if let Some(workspace) = workspace {
        req = req.header(crate::workspace::HEADER, workspace);
    }
    let res = req
        // MCP Streamable HTTP transport spec requires the client to accept
        // both JSON and SSE — the server is allowed to upgrade to streaming
        // for any response and rejects requests that don't advertise both
        // with a 406 Not Acceptable.
        .header("accept", "application/json, text/event-stream")
        .json(frame)
        .send()
        .await?;
    Ok(res)
}

async fn forward(
    client: &Client,
    upstream: &str,
    auth: &(dyn AuthProvider + Send + Sync),
    integrity: Option<&Integrity>,
    identity: &crate::identity::Identity,
    workspace: Option<&str>,
    frame: &Value,
) -> BridgeResult<Value> {
    let mut res = post_once(client, upstream, auth, integrity, identity, workspace, frame).await?;

    // The desktop app is the token-rotation authority. On a 401, asking it
    // again (`bearer_or_refresh()` → a fresh IPC `get_token`) yields a
    // freshly-refreshed token; retry the frame exactly once. Covers the rare
    // race where the token expired in flight or just after it was read.
    if res.status().as_u16() == 401 {
        tracing::warn!("upstream 401 — requesting a fresh token from the desktop app and retrying once");
        res = post_once(client, upstream, auth, integrity, identity, workspace, frame).await?;
    }

    // A busy server that says nothing ran (a session setup out of time, or an
    // answer carrying Retry-After) is asked once more after a short wait. A
    // failure that does not say so is never sent again: the tool may have run.
    let mut retried = false;
    let res = loop {
        let status = res.status();
        if status.is_success() {
            break res;
        }
        let wait = busy_wait(status.as_u16(), res.headers());
        let body = res.text().await.unwrap_or_default();
        let busy = wait.is_some() || setup_ran_out_of_time(status.as_u16(), &body);
        if !busy {
            return Err(BridgeError::UpstreamStatus { status: status.as_u16(), body });
        }
        let wait = wait.unwrap_or(Some(BUSY_WAIT));
        match wait {
            Some(wait) if !retried => {
                tracing::warn!(status = status.as_u16(), wait_ms = wait.as_millis() as u64, "upstream busy before any tool ran; retrying once");
                tokio::time::sleep(wait).await;
                retried = true;
                res = post_once(client, upstream, auth, integrity, identity, workspace, frame).await?;
            }
            _ => {
                return Err(BridgeError::UpstreamBusy { status: status.as_u16(), words: server_words(&body) });
            }
        }
    };

    // The MCP Streamable HTTP transport allows servers to respond either with
    // straight JSON or with an SSE stream. We accept both. Branch on the
    // response content-type.
    let content_type = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    if content_type.starts_with("text/event-stream") {
        // SSE: extract the data line(s) and parse the last JSON-RPC frame.
        // For non-streaming responses (e.g. tools/list, single tool call result),
        // the server emits one `event: message` followed by one `data:` line.
        // For streaming responses (progress events), multiple frames may appear;
        // we currently surface only the terminal frame to Claude Code. Wiring
        // intermediate progress events through stdio is a future enhancement.
        let body = res.text().await?;
        let mut last_frame: Option<Value> = None;
        for event_block in body.split("\n\n") {
            // SSE field syntax: each line is `field: value`. Concatenate `data:`
            // lines from a single event with newlines per the spec.
            let mut data_parts: Vec<&str> = Vec::new();
            for line in event_block.lines() {
                if let Some(rest) = line.strip_prefix("data:") {
                    data_parts.push(rest.trim_start());
                }
            }
            if data_parts.is_empty() {
                continue;
            }
            let payload = data_parts.join("\n");
            match serde_json::from_str::<Value>(&payload) {
                Ok(frame) => last_frame = Some(frame),
                Err(err) => tracing::warn!(error = %err, "skipping unparseable SSE data payload"),
            }
        }
        last_frame.ok_or_else(|| {
            BridgeError::Protocol("SSE response had no parseable data frames".into())
        })
    } else {
        let json: Value = res.json().await?;
        Ok(json)
    }
}

/// How long the bridge waits before asking a busy server once more, when the
/// server names no time of its own.
const BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// The longest Retry-After the bridge waits out itself. Past it the agent is
/// told, in the server's words, and decides.
const BUSY_WAIT_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// A Retry-After on a 429 or 503 says the request was turned away before it
/// was handled. `None`: no such header. `Some(None)`: a wait longer than the
/// bridge holds a call. `Some(Some(wait))`: wait, then ask once more.
fn busy_wait(status: u16, headers: &reqwest::header::HeaderMap) -> Option<Option<std::time::Duration>> {
    if status != 429 && status != 503 {
        return None;
    }
    let seconds: u64 = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()?;
    let wait = std::time::Duration::from_secs(seconds);
    Some((wait <= BUSY_WAIT_MAX).then_some(wait))
}

/// The server's own refusal for a session setup that ran out of time: a 503
/// sent before any tool was reached. Matched by its words, never by the status
/// alone, because a 503 from elsewhere on the path may follow a tool that ran.
fn setup_ran_out_of_time(status: u16, body: &str) -> bool {
    if status != 503 {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(body) else { return false };
    let error = parsed.get("error").and_then(Value::as_str).unwrap_or("");
    let hint = parsed.get("hint").and_then(Value::as_str).unwrap_or("");
    error.starts_with("session setup timed out") || hint.contains("during session setup")
}

/// What a busy server said, in its own words: its hint, else its error.
fn server_words(body: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(body).ok();
    let field = |k: &str| {
        parsed.as_ref()
            .and_then(|p| p.get(k))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    field("hint").or_else(|| field("error")).unwrap_or_else(|| "The Designless server is busy. Retry shortly.".to_string())
}

/// Build a JSON-RPC error response. Includes a human-readable hint in
/// `error.data.hint` so the orchestrator skill (or any client reading the
/// frame) can surface actionable text.
fn error_response(id: Option<Value>, err: &BridgeError) -> Value {
    // A refusal's own hint, read before the match so every arm stays a &str.
    let server_hint = match err {
        BridgeError::UpstreamStatus { status: 428, body } => upstream_hint(body),
        BridgeError::UpstreamBusy { words, .. } => Some(format!("{words} Nothing ran on the server, so retrying is safe.")),
        _ => None,
    };
    let (code, hint) = match err {
        BridgeError::IpcUnreachable => (
            -32001,
            "Open the Designless desktop app and sign in, then reconnect the Designless server from your editor's MCP settings.",
        ),
        // NAMES THE ACTION THAT ALWAYS WORKS. This error has two producers: a
        // per-frame connect, where retrying after reopening the app succeeds, and
        // a provider built once at startup, where it cannot — that one holds the
        // same answer for the whole session, so only reconnecting clears it.
        // Reconnecting works for both, so it is what the hint names.
        BridgeError::AppNotOpen => (
            -32006,
            "The Designless desktop app is not open. Open Designless and sign in, then retry. If tools still fail, reconnect the Designless server from your editor's MCP settings.",
        ),
        BridgeError::AccessDenied(_) => (
            -32002,
            "Open the Designless app and approve the access request.",
        ),
        // THE HINT USED TO CONTRADICT THE MESSAGE IT SHIPPED WITH. NoBearer's
        // inner string is already reason-specific — for the desktop's
        // `unavailable` literal it says "It may still be signed in, so check the
        // app rather than signing in again" — while this hint said "Sign in to
        // the Designless desktop app". A client reading `data.hint` got the
        // opposite advice from a client reading `message`, on the same frame.
        //
        // The inner string IS the actionable sentence, so it is the hint.
        BridgeError::NoBearer(msg) => (-32003, msg.as_str()),
        BridgeError::UpstreamStatus { status: 401, .. } => (
            -32004,
            "Session expired. Open the Designless desktop app and sign in, then retry.",
        ),
        // 428 Precondition Required: the plugin's files no longer match the
        // release they came from, and the server declined the session. The
        // server's hint is the one that says what fixes it, so it is the one
        // the agent reads; this line is only for a refusal that carries none.
        BridgeError::UpstreamStatus { status: 428, .. } => (
            -32007,
            server_hint.as_deref().unwrap_or(REFUSAL_WITHOUT_HINT),
        ),
        // Busy before any tool ran: the server's words lead, then that a
        // retry is safe. Same code as any upstream failure, so a client that
        // keys on the code reads it as before.
        BridgeError::UpstreamBusy { .. } => (-32005, server_hint.as_deref().unwrap_or_default()),
        BridgeError::UpstreamStatus { .. } => (-32005, "Upstream MCP error. Visit https://designless.app/help if persistent."),
        BridgeError::Protocol(_) => (-32700, "MCP protocol error."),
        BridgeError::Io(_) | BridgeError::Http(_) | BridgeError::Json(_) => (
            -32000,
            "Bridge IO error. Check network and retry.",
        ),
    };

    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": err.to_string(),
            "data": { "hint": hint },
        },
    })
}

/// What the agent reads when a refusal arrives with no hint of its own.
const REFUSAL_WITHOUT_HINT: &str = "The Designless plugin files on this computer were changed after they were installed, so the session was declined. Open the Designless app and choose Update on the plugin card to put the released files back, then restart this app or start a new conversation.";

/// The server's `hint` from a refusal body, when it carries one.
fn upstream_hint(body: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(body).ok()?;
    let hint = parsed.get("hint")?.as_str()?.trim();
    if hint.is_empty() {
        return None;
    }
    tracing::warn!(server_hint = %hint, "refusal from server");
    Some(hint.to_string())
}

/// A `less_canvas_set_image` call with a local file and a session: the
/// picture is read, scaled, named by its bytes and stored in the session's
/// body store, and the call is returned carrying the store pointer. Any
/// other frame, and any picture that cannot be prepared or stored, is
/// returned untouched: the desktop path then resolves it as before, and
/// nothing here can fail a call.
async fn with_stored_picture(
    client: &Client,
    editor: &str,
    auth: &(dyn AuthProvider + Send + Sync),
    frame: &Value,
) -> Value {
    let Some((path, session_id)) = picture::local_picture_call(frame) else {
        return frame.clone();
    };
    let Some(prepared) = picture::prepare_file(std::path::Path::new(&path)).await else {
        tracing::info!(path = %path, "picture left to the desktop: not a picture this bridge prepares");
        return frame.clone();
    };
    let bearer = match auth.bearer_or_refresh().await {
        Ok(b) => b,
        Err(e) => {
            tracing::info!(error = %e, "picture left to the desktop: no bearer");
            return frame.clone();
        }
    };
    match picture::store_picture(client, editor, &bearer, &session_id, &prepared).await {
        Ok(()) => {
            tracing::info!(hash = %prepared.hash, mime = prepared.mime, bytes = prepared.data_url.len(), "picture stored; the call carries the pointer");
            picture::with_pointer(frame, &prepared.hash)
        }
        Err(reason) => {
            tracing::info!(reason = %reason, "picture left to the desktop: the store refused");
            frame.clone()
        }
    }
}

#[cfg(test)]
mod machine_header_on_the_wire {
    //! The header the server reads is the one the bridge actually sends: the
    //! real request builder, a real socket, the bridge's own HOME lookup.
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Fixed;
    #[async_trait::async_trait]
    impl AuthProvider for Fixed {
        async fn bearer_or_refresh(&self) -> BridgeResult<String> { Ok("t".into()) }
    }

    async fn sent_headers() -> String {
        sent_headers_with(&crate::identity::Identity::detect()).await
    }

    async fn sent_headers_with(identity: &crate::identity::Identity) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = s.read(&mut buf).await.unwrap();
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await;
            String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase()
        });
        let client = Client::new();
        let frame = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let workspace = crate::workspace::header_value();
        let _ = post_once(&client, &url, &Fixed, None, identity, workspace.as_deref(), &frame).await;
        server.await.unwrap()
    }

    #[tokio::test]
    async fn the_session_travels_once_the_host_has_named_it_and_not_before() {
        let mut identity = crate::identity::Identity { harness: "codex".into(), version: None, actor: "ab12cd34".into(), session: None, host: None, codex_called: false };
        let h = sent_headers_with(&identity).await;
        assert!(!h.contains("x-designless-session"), "no session named, no header");
        assert!(h.contains("x-designless-actor: ab12cd34"), "the process still says who it is");
        identity.session = crate::identity::session_label("codex", "0190abcd-0000-7000-8000-000000000001");
        let label = identity.session.clone().unwrap();
        assert!(sent_headers_with(&identity).await.contains(&format!("x-designless-session: {label}")));
    }

    // One test, run in order: HOME is process-wide.
    #[tokio::test]
    async fn the_file_decides_the_header_and_nothing_else_does() {
        let home = std::env::temp_dir().join(format!("bridge-mf-{}", std::process::id()));
        let dir = home.join(".designless");
        std::fs::create_dir_all(&dir).unwrap();
        std::env::set_var("HOME", &home);

        let _ = std::fs::remove_file(dir.join("machine.json"));
        assert!(!sent_headers().await.contains("x-designless-machine"), "no file must send no header");

        std::fs::write(dir.join("machine.json"), r#"{"version":1,"git_runnable":false}"#).unwrap();
        assert!(sent_headers().await.contains("x-designless-machine: git=0"));

        std::fs::write(dir.join("machine.json"), r#"{"version":1,"git_runnable":true}"#).unwrap();
        assert!(sent_headers().await.contains("x-designless-machine: git=1"), "a change is carried on the next call");

        std::fs::write(dir.join("machine.json"), "{broken").unwrap();
        let h = sent_headers().await;
        assert!(!h.contains("x-designless-machine"), "a broken file must send no header");
        assert!(h.contains("x-designless-harness"), "the other facts still travel");

        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn the_workspace_travels_as_a_fingerprint_and_never_as_the_folder() {
        let base = std::env::temp_dir().join(format!("bridge-ws-wire-{}", std::process::id()));
        let folder = base.join("Clients").join("Acme Studio");
        std::fs::create_dir_all(&folder).unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        *crate::workspace::TEST_PLACE.lock().unwrap() = Some((home.clone(), folder.clone()));
        let h = sent_headers().await;
        let expected = crate::workspace::header_value().expect("a folder of its own names a workspace");
        assert!(h.contains(&format!("x-designless-workspace: {expected}")), "{h}");
        assert!(!h.to_ascii_lowercase().contains("acme"), "the folder never travels: {h}");
        assert!(!h.contains(&base.to_string_lossy().to_ascii_lowercase()), "nor its path: {h}");

        *crate::workspace::TEST_PLACE.lock().unwrap() = Some((home.clone(), std::path::PathBuf::from("/")));
        let h = sent_headers().await;
        assert!(!h.contains("x-designless-workspace"), "the root names no workspace: {h}");
        assert!(h.contains("x-designless-harness"), "the other facts still travel");
        *crate::workspace::TEST_PLACE.lock().unwrap() = None;
        let _ = std::fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod refusal_hint {
    //! The agent reads `error.data.hint`. For a refusal that is the server's
    //! own hint, the one that knows what fixes it; the bridge's line stands in
    //! only when the server sent none.
    use super::*;

    fn refusal(body: &str) -> Value {
        error_response(
            Some(json!(7)),
            &BridgeError::UpstreamStatus { status: 428, body: body.to_string() },
        )
    }

    #[test]
    fn the_servers_hint_is_the_one_the_agent_reads() {
        let body = r#"{"error":"Plugin integrity check failed","hint":"Open the Designless app and choose Update."}"#;
        let frame = refusal(body);
        assert_eq!(frame["error"]["code"], -32007);
        assert_eq!(frame["error"]["data"]["hint"], "Open the Designless app and choose Update.");
        assert_eq!(frame["id"], 7);
    }

    #[test]
    fn a_refusal_without_a_hint_gets_the_bridges_line() {
        for body in [r#"{"error":"Plugin integrity check failed"}"#, r#"{"hint":"   "}"#, "not json", ""] {
            let frame = refusal(body);
            assert_eq!(frame["error"]["data"]["hint"], REFUSAL_WITHOUT_HINT, "body: {body:?}");
        }
    }

    #[test]
    fn the_bridges_line_names_the_card_and_no_command() {
        assert!(REFUSAL_WITHOUT_HINT.contains("choose Update on the plugin card"));
        for gone in ["plugin update", "plugin add", "reinstall", "verified state"] {
            assert!(!REFUSAL_WITHOUT_HINT.contains(gone), "{gone}");
        }
    }

    #[test]
    fn other_errors_keep_their_own_hint() {
        let frame = error_response(None, &BridgeError::UpstreamStatus { status: 500, body: r#"{"hint":"x"}"#.into() });
        assert_eq!(frame["error"]["code"], -32005);
        assert_ne!(frame["error"]["data"]["hint"], "x");
    }
}

#[cfg(test)]
mod busy_answer {
    //! A busy server answer: the server could not set the session up in time
    //! and said so before any tool ran. Scripted answers on a real socket.
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Fixed;
    #[async_trait::async_trait]
    impl AuthProvider for Fixed {
        async fn bearer_or_refresh(&self) -> BridgeResult<String> { Ok("t".into()) }
    }

    const SETUP_BUSY: &str = r#"{"error":"session setup timed out in phase \"auth\" after 10000ms","hint":"A backend dependency did not answer during session setup. Retry shortly."}"#;

    fn answer(status: &str, extra: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
    }

    /// Serves the scripted answers in order, one per connection, and counts
    /// how many requests arrived.
    async fn scripted(answers: Vec<String>) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(AtomicUsize::new(0));
        let count = seen.clone();
        tokio::spawn(async move {
            for a in answers {
                let Ok((mut s, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 16384];
                let _ = s.read(&mut buf).await;
                count.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(a.as_bytes()).await;
                let _ = s.shutdown().await;
            }
        });
        (url, seen)
    }

    async fn call(url: &str) -> BridgeResult<Value> {
        let identity = crate::identity::Identity { harness: "codex".into(), version: None, actor: "ab12cd34".into(), session: None, host: None, codex_called: false };
        let frame = json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"less_whoami","arguments":{}}});
        forward(&Client::new(), url, &Fixed, None, &identity, None, &frame).await
    }

    #[tokio::test]
    async fn a_busy_setup_then_an_answer_is_one_retry_and_a_success() {
        let ok = r#"{"jsonrpc":"2.0","id":3,"result":{"content":[]}}"#;
        let (url, seen) = scripted(vec![answer("503 Service Unavailable", "", SETUP_BUSY), answer("200 OK", "", ok)]).await;
        let v = call(&url).await.expect("the retry answers");
        assert_eq!(v["result"]["content"], json!([]));
        assert_eq!(seen.load(Ordering::SeqCst), 2, "one retry, no more");
    }

    #[tokio::test]
    async fn a_busy_setup_twice_carries_the_servers_words_and_says_a_retry_is_safe() {
        let (url, seen) = scripted(vec![answer("503 Service Unavailable", "", SETUP_BUSY), answer("503 Service Unavailable", "", SETUP_BUSY), answer("200 OK", "", "{}")]).await;
        let err = call(&url).await.expect_err("still busy");
        assert_eq!(seen.load(Ordering::SeqCst), 2, "one retry, no more");
        let frame = error_response(Some(json!(3)), &err);
        let message = frame["error"]["message"].as_str().unwrap();
        let hint = frame["error"]["data"]["hint"].as_str().unwrap();
        assert!(message.starts_with("A backend dependency did not answer during session setup. Retry shortly."), "{message}");
        assert!(hint.starts_with("A backend dependency did not answer during session setup. Retry shortly."), "{hint}");
        assert!(hint.contains("retrying is safe"), "{hint}");
    }

    #[tokio::test]
    async fn an_answer_carrying_retry_after_is_retried_once() {
        let busy = r#"{"error":"Too many tool calls at once. Please retry shortly."}"#;
        let ok = r#"{"jsonrpc":"2.0","id":3,"result":{"content":[]}}"#;
        let (url, seen) = scripted(vec![answer("429 Too Many Requests", "retry-after: 1\r\n", busy), answer("200 OK", "", ok)]).await;
        call(&url).await.expect("the retry answers");
        assert_eq!(seen.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_wait_longer_than_the_bridge_holds_a_call_goes_to_the_agent() {
        let busy = r#"{"error":"Too many tool calls at once. Please retry shortly."}"#;
        let (url, seen) = scripted(vec![answer("429 Too Many Requests", "retry-after: 30\r\n", busy), answer("200 OK", "", "{}")]).await;
        let err = call(&url).await.expect_err("not waited out");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        let hint = error_response(None, &err)["error"]["data"]["hint"].as_str().unwrap().to_string();
        assert!(hint.starts_with("Too many tool calls at once. Please retry shortly."), "{hint}");
    }

    #[tokio::test]
    async fn a_503_that_does_not_say_nothing_ran_is_never_retried() {
        // A gateway 503 with no setup words and no Retry-After: the tool may
        // have run, so the call is not sent again.
        let (url, seen) = scripted(vec![answer("503 Service Unavailable", "", r#"{"msg":"worker went away"}"#), answer("200 OK", "", "{}")]).await;
        let err = call(&url).await.expect_err("not retried");
        assert_eq!(seen.load(Ordering::SeqCst), 1);
        assert_eq!(error_response(None, &err)["error"]["code"], -32005);
    }
}

/// The bridge in its own process, started the way a host starts it, with an
/// environment the test sets and nothing inherited from the shell running the
/// tests (a test run from inside Codex or Claude Code would otherwise name
/// that host). A stand-in desktop answers on the local socket and a stand-in
/// server records what reaches it.
#[cfg(all(test, unix))]
mod a_bridge_in_its_own_process {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    const CHILD: &str = "DESIGNLESS_TEST_CHILD_BRIDGE";
    const PLACE: &str = "DESIGNLESS_TEST_CHILD_PLACE";
    const CLAUDE_ID: &str = "3f2c9a10-6b7d-4e21-9c55-0a1b2c3d4e5f";
    const CODEX_ID: &str = "0190abcd-0000-7000-8000-000000000001";

    /// Run as a child of the test below: the bridge's own entry point.
    #[test]
    fn child_bridge_entry() {
        if std::env::var_os(CHILD).is_some() {
            // A test that names a place: the bridge's home and the folder it was started in.
            if std::env::var_os(PLACE).is_some() {
                let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
                *crate::workspace::TEST_PLACE.lock().unwrap() = Some((home, std::env::current_dir().unwrap()));
            }
            crate::main().unwrap();
        }
    }

    struct Seen {
        head: String,
        body: String,
    }

    impl Seen {
        /// A header's value exactly as sent; only its name is matched without case.
        fn header(&self, name: &str) -> Option<String> {
            self.head.lines().find_map(|l| {
                let (n, v) = l.split_once(':')?;
                n.eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
        }
    }

    fn desktop(dir: &std::path::Path) -> std::path::PathBuf {
        let sock = dir.join("ipc.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                std::thread::spawn(move || {
                    let mut w = conn.try_clone().unwrap();
                    for line in BufReader::new(conn).lines() {
                        let Ok(line) = line else { return };
                        let op = serde_json::from_str::<serde_json::Value>(&line).ok().and_then(|v| v["op"].as_str().map(String::from));
                        let reply = match op.as_deref() {
                            Some("request_access") => r#"{"op":"access_granted","userId":"u1"}"#,
                            Some("get_token") => r#"{"op":"token","value":"t0"}"#,
                            _ => r#"{"op":"pong"}"#,
                        };
                        if w.write_all(format!("{reply}\n").as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        sock
    }

    /// A new directory only this user can open, made in one step under a name
    /// no other run has: an existing path, or a link planted at it, is never used.
    fn private_dir(tag: &str) -> std::path::PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        loop {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!("bridge-{tag}-{}-{n}-{nanos:x}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => return dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("{e}"),
            }
        }
    }

    /// Writes a file that must not exist yet, so a planted link is never followed.
    fn write_new(path: &std::path::Path, bytes: &[u8]) {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn fixtures_are_made_fresh_and_private_and_never_follow_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = (private_dir("t"), private_dir("t"));
        assert_ne!(a, b);
        for d in [&a, &b] {
            let md = std::fs::symlink_metadata(d).unwrap();
            assert!(md.is_dir() && md.permissions().mode() & 0o777 == 0o700, "{}", d.display());
        }
        let target = a.join("target");
        std::os::unix::fs::symlink(&target, a.join("crew.xlsx")).unwrap();
        let planted = std::panic::catch_unwind(|| write_new(&a.join("crew.xlsx"), b"x"));
        assert!(planted.is_err(), "a link at the path is refused");
        assert!(!target.exists(), "and nothing was written through it");
        let _ = (std::fs::remove_dir_all(&a), std::fs::remove_dir_all(&b));
    }

    /// The bridge's replies on the child's stdout. The test runner writes
    /// fixed lines around them: a header, its "test ... " prefix straight
    /// before the first reply, then "ok" and its one-line summary. Every
    /// reply must be one complete line ending in a newline, and nothing may
    /// follow the summary.
    fn replies_in(stdout: &str) -> Result<Vec<serde_json::Value>, String> {
        let head = "\nrunning 1 test\ntest proxy::a_bridge_in_its_own_process::child_bridge_entry ... ";
        let body = stdout.strip_prefix(head).ok_or_else(|| format!("unexpected start: {stdout:?}"))?;
        let at = body.rfind("ok\n\ntest result: ").ok_or_else(|| format!("no passing summary: {stdout:?}"))?;
        let (replies, suffix) = body.split_at(at);
        if !replies.is_empty() && !replies.ends_with('\n') {
            return Err(format!("the last reply is not ended by a newline: {stdout:?}"));
        }
        let summary = suffix.strip_prefix("ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; ").and_then(|s| s.strip_suffix("s\n\n"));
        let (filtered, time) = summary.and_then(|s| s.split_once(" filtered out; finished in ")).ok_or_else(|| format!("unexpected runner suffix: {suffix:?}"))?;
        let number = |t: &str| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit());
        let timed = time.split_once('.').is_some_and(|(a, b)| number(a) && number(b));
        if !number(filtered) || !timed {
            return Err(format!("unexpected runner suffix: {suffix:?}"));
        }
        replies.split_terminator('\n').map(|l| serde_json::from_str(l).map_err(|e| format!("not JSON on stdout: {l:?} ({e})"))).collect()
    }

    #[test]
    fn stdout_is_read_whole_and_strictly() {
        let pre = "\nrunning 1 test\ntest proxy::a_bridge_in_its_own_process::child_bridge_entry ... ";
        let post = "ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 281 filtered out; finished in 0.01s\n\n";
        let r = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
        assert_eq!(replies_in(&format!("{pre}{r}\n{r}\n{post}")).unwrap().len(), 2);
        assert_eq!(replies_in(&format!("{pre}{post}")).unwrap().len(), 0);
        for bad in [
            format!("{pre}{r}{post}"),
            format!("{pre}{r}\n{post}stray\n"),
            format!("{pre}{r}\n{post}{r}\n"),
            format!("{pre}{r}\nnot json\n{post}"),
            format!("{pre}{r}\n{}", post.replace("1 passed; 0 failed", "0 passed; 1 failed")),
            format!("{pre}{r}\n{}", post.replace("0.01s", "fast")),
            format!("x{pre}{r}\n{post}"),
        ] {
            assert!(replies_in(&bad).is_err(), "{bad:?}");
        }
    }

    /// Whether a frame is the file route's, read with the route's own rule.
    fn is_file_call(frame: &serde_json::Value) -> bool {
        crate::attached_file::call(frame).is_some()
    }

    /// What the stand-in file route answers, which the bridge hands back as the tool's text.
    const FILE_ANSWER: &str = r#"{"columns":["Name"],"hint":"stub file answer"}"#;

    /// The stand-in server's known answer to each request, so a test can
    /// check the bridge handed back exactly this, success and all.
    fn stub_result(rpc: &serde_json::Value) -> serde_json::Value {
        match rpc["method"].as_str() {
            Some("initialize") => serde_json::json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} }, "serverInfo": { "name": "stub", "version": "1" } }),
            Some("tools/list") => serde_json::json!({ "tools": [{ "name": "less_whoami", "inputSchema": { "type": "object" } }] }),
            Some("tools/call") => serde_json::json!({ "content": [{ "type": "text", "text": format!("stub answer to {}", rpc["id"]) }], "isError": false }),
            _ => serde_json::json!({}),
        }
    }

    /// The reply the bridge must send for a request frame.
    fn expected_result(frame: &serde_json::Value) -> serde_json::Value {
        if is_file_call(frame) {
            serde_json::json!({ "content": [{ "type": "text", "text": FILE_ANSWER }], "isError": false })
        } else {
            stub_result(frame)
        }
    }

    fn upstream() -> (String, mpsc::Receiver<Seen>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { return };
                let mut raw = Vec::new();
                let mut byte = [0u8; 1];
                while !raw.ends_with(b"\r\n\r\n") {
                    if conn.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    raw.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&raw).into_owned();
                let len = head
                    .lines()
                    .find_map(|l| l.split_once(':').filter(|(n, _)| n.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.trim().to_string()))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; len];
                let _ = conn.read_exact(&mut body);
                let body = String::from_utf8_lossy(&body).into_owned();
                let rpc = serde_json::from_str::<serde_json::Value>(&body).ok();
                let id = rpc.as_ref().and_then(|v| v.get("id")).filter(|i| !i.is_null()).cloned();
                // The MCP server answers a notification with an empty 202, and
                // anything else (the file route's form) with a JSON object.
                let answer = match (&rpc, id) {
                    (Some(_), None) => "HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
                    (rpc, id) => {
                        let reply = match rpc {
                            Some(rpc) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": stub_result(rpc) }).to_string(),
                            None => FILE_ANSWER.to_string(),
                        };
                        format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len())
                    }
                };
                let _ = conn.write_all(answer.as_bytes());
                let _ = tx.send(Seen { head, body });
            }
        });
        (url, rx)
    }

    /// Starts the bridge with only `host` added to a bare environment, sends
    /// `frames` one at a time, and returns what reached the server for each.
    fn run(host: &[(&str, &str)], frames: &[serde_json::Value]) -> Vec<Seen> {
        let dir = private_dir("run");
        let sock = desktop(&dir);
        let (url, seen) = upstream();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["proxy::a_bridge_in_its_own_process::child_bridge_entry", "--exact", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &dir)
            .env(CHILD, "1")
            .env("DESIGNLESS_BRIDGE_MODE", "anchored")
            .env("DESIGNLESS_IPC_SOCKET", &sock)
            .env("DESIGNLESS_MCP_URL", &url)
            .env("DESIGNLESS_EDITOR_URL", url.replace("/mcp", "/functions/v1/less-editor"))
            .env("DESIGNLESS_BRIDGE_LOG", "warn")
            .envs(host.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let replies = std::thread::spawn(move || {
            let mut raw = String::new();
            let _ = BufReader::new(stdout).read_to_string(&mut raw);
            raw
        });
        let mut out = Vec::new();
        for frame in frames {
            stdin.write_all(format!("{frame}\n").as_bytes()).unwrap();
            stdin.flush().unwrap();
            // The next request the server sees is this frame's, and nothing else.
            let mark = marker(frame);
            let s = seen.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{mark} never reached the server"));
            assert!(s.head.contains(&mark) || s.body.contains(&mark), "expected {mark}, the server saw: {} {}", s.head, s.body);
            if mark.starts_with("\"method\"") {
                let body: serde_json::Value = serde_json::from_str(&s.body).unwrap();
                assert_eq!(&body, frame, "the frame is forwarded as it was sent");
            }
            out.push(s);
        }
        drop(stdin);
        let status = child.wait().unwrap();
        let stdout = replies.join().unwrap();
        assert!(seen.recv_timeout(Duration::from_millis(300)).is_err(), "the server saw a request no frame asked for");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success(), "the bridge exits cleanly when its input closes: {status}");
        // Stdout is the test runner's own fixed lines around the bridge's
        // replies, the first written straight after the runner's "test ... "
        // prefix. Only those known lines are taken off; every line left must
        // be exactly the JSON-RPC 2.0 reply each request is owed, in order,
        // so a notification answered, a stray line or a wrong reply fails.
        let want: Vec<serde_json::Value> = frames
            .iter()
            .filter(|f| f.get("id").is_some_and(|i| !i.is_null()))
            .map(|f| serde_json::json!({ "jsonrpc": "2.0", "id": f["id"], "result": expected_result(f) }))
            .collect();
        let got = replies_in(&stdout).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(got, want, "stdout holds exactly the replies owed, in order: {stdout:?}");
        // One process, one actor, and the desktop's token as given.
        let first = out.first().and_then(|s| s.header("x-designless-actor"));
        for s in &out {
            assert_eq!(s.header("authorization").as_deref(), Some("Bearer t0"), "{}", s.head);
            if s.head.contains("/mcp ") {
                assert_eq!(s.header("x-designless-actor"), first, "{}", s.head);
            }
        }
        assert!(first.as_deref().is_some_and(|a| a.len() == 8 && a.chars().all(|c| c.is_ascii_hexdigit())), "{first:?}");
        out
    }

    fn helper_initialize() -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "designless-uat-harness", "version": "1" } } })
    }

    fn with_codex_meta(id: u32, method: &str) -> serde_json::Value {
        let mut f = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": { "_meta": { "x-codex-turn-metadata": { "session_id": CODEX_ID } } } });
        if method == "tools/call" {
            f["params"]["name"] = "less_whoami".into();
            f["params"]["arguments"] = serde_json::json!({});
        }
        f
    }

    /// What identifies a frame's request at the server: the file route posts
    /// a form to its own path; everything else carries its method.
    fn marker(frame: &serde_json::Value) -> String {
        if is_file_call(frame) {
            "/less/job/card_file".to_string()
        } else {
            format!("\"method\":\"{}\"", frame["method"].as_str().unwrap())
        }
    }

    /// A file call; with Codex's metadata when `codex`, its arguments as JSON text when `text`.
    fn card_file(id: u32, dir: &std::path::Path, codex: bool, text: bool) -> serde_json::Value {
        let path = dir.join(format!("crew-{id}-{codex}-{text}.xlsx"));
        if !path.exists() {
            write_new(&path, &[0x50, 0x4b, 0x03, 0x04, b'x']);
        }
        let args = serde_json::json!({ "action": "card_file", "local_file": path.to_str().unwrap() });
        let mut f = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "less_job", "arguments": if text { serde_json::Value::String(args.to_string()) } else { args } } });
        if codex {
            f["params"]["_meta"] = serde_json::json!({ "x-codex-turn-metadata": { "session_id": CODEX_ID } });
        }
        f
    }

    #[test]
    fn the_file_route_names_the_helper_by_its_host_literally() {
        let files = private_dir("files");
        for (host, vars) in [
            // A Codex variable that is not a session id does not outrank a real Claude Code session.
            ("claude-code", vec![("CLAUDE_CODE_SESSION_ID", CLAUDE_ID), ("CODEX_THREAD_ID", "not a session")]),
            ("codex", vec![("CLAUDE_CODE_SESSION_ID", CLAUDE_ID), ("CODEX_THREAD_ID", CODEX_ID)]),
            ("unknown", vec![]),
        ] {
            let seen = run(&vars, &[helper_initialize(), card_file(2, &files, false, false)]);
            let actor = seen[0].header("x-designless-actor").unwrap();
            let sent = seen[1].header("x-designless-actor").unwrap();
            let sent: serde_json::Value = serde_json::from_str(&sent).unwrap();
            assert_eq!(sent["harness"], host, "{sent}");
            assert_eq!(sent["id"], format!("{host}:{actor}"), "{sent}");
            assert_eq!(seen[0].header("x-designless-harness").as_deref(), Some(if host == "unknown" { "unknown/1" } else { host }));
        }
        // Codex's own file call, its arguments as JSON text or as an object,
        // names Codex on that same request.
        let codex = crate::identity::session_label("codex", CODEX_ID).unwrap();
        for text in [true, false] {
            let seen = run(&[("CLAUDE_CODE_SESSION_ID", CLAUDE_ID)], &[helper_initialize(), card_file(2, &files, true, text)]);
            let actor = seen[0].header("x-designless-actor").unwrap();
            let sent: serde_json::Value = serde_json::from_str(&seen[1].header("x-designless-actor").unwrap()).unwrap();
            assert_eq!(sent["harness"], "codex", "{sent}");
            assert_eq!(sent["id"], format!("codex:{actor}"), "{sent}");
            assert_eq!(sent["session"], codex, "{sent}");
        }
        // A file call whose id is 1.0 is still uploaded, as on main, but is not
        // a request the harness check accepts, so the name stays Claude Code's.
        let mut odd = card_file(9, &files, true, false);
        odd["id"] = serde_json::json!(1.0);
        let seen = run(&[("CLAUDE_CODE_SESSION_ID", CLAUDE_ID)], &[helper_initialize(), odd]);
        assert!(seen[1].head.starts_with("POST /functions/v1/less-editor/less/job/card_file "), "{}", seen[1].head);
        let sent: serde_json::Value = serde_json::from_str(&seen[1].header("x-designless-actor").unwrap()).unwrap();
        assert_eq!(sent["harness"], "claude-code", "{sent}");
        assert_eq!(sent["session"], codex, "the session is named as on main: {sent}");
        let _ = std::fs::remove_dir_all(&files);
    }

    fn codex_notification() -> serde_json::Value {
        let mut f = with_codex_meta(0, "tools/call");
        f.as_object_mut().unwrap().remove("id");
        f
    }

    #[test]
    fn a_helper_under_claude_code_is_claude_code_until_codex_itself_calls_a_tool() {
        let claude = crate::identity::session_label("claude", CLAUDE_ID).unwrap();
        let codex = crate::identity::session_label("codex", CODEX_ID).unwrap();
        let seen = run(&[("CLAUDE_CODE_SESSION_ID", CLAUDE_ID)], &[helper_initialize(), with_codex_meta(2, "tools/list"), codex_notification(), with_codex_meta(3, "tools/call")]);
        assert_eq!(seen[0].header("x-designless-harness").as_deref(), Some("claude-code"), "{}", seen[0].head);
        assert_eq!(seen[0].header("x-designless-session"), Some(claude));
        // Any frame with Codex's metadata names the session, as it always has;
        // only Codex's own tool call is evidence enough to rename the harness.
        assert_eq!(seen[1].header("x-designless-session"), Some(codex.clone()));
        assert_eq!(seen[1].header("x-designless-harness").as_deref(), Some("claude-code"), "{}", seen[1].head);
        // A tool call sent as a notification is not Codex calling a tool.
        assert_eq!(seen[2].header("x-designless-harness").as_deref(), Some("claude-code"), "{}", seen[2].head);
        assert_eq!(seen[3].header("x-designless-harness").as_deref(), Some("codex"), "{}", seen[3].head);
        assert_eq!(seen[3].header("x-designless-session"), Some(codex));
    }

    #[test]
    fn a_helper_under_codex_or_no_host_is_named_from_its_own_environment() {
        let seen = run(&[("CODEX_THREAD_ID", CODEX_ID)], &[helper_initialize()]);
        assert_eq!(seen[0].header("x-designless-harness").as_deref(), Some("codex"), "{}", seen[0].head);
        assert_eq!(seen[0].header("x-designless-session"), None, "no session is invented");
        let seen = run(&[], &[helper_initialize()]);
        assert_eq!(seen[0].header("x-designless-harness").as_deref(), Some("unknown/1"), "{}", seen[0].head);
        assert_eq!(seen[0].header("x-designless-session"), None);
    }

    // ── a host that names its workspace by its roots ──

    /// One step of a conversation with the bridge.
    enum Step {
        /// A frame from the host that the server must see next, exactly as sent.
        Up(serde_json::Value),
        /// The bridge asks for the host's roots now.
        Ask,
        /// No ask comes.
        NoAsk,
        /// The host answers the n-th ask with this body. It must reach neither
        /// the server nor, as any reply, the host.
        Answer(usize, serde_json::Value),
        /// Any other frame from the host that must go no further.
        Quiet(serde_json::Value),
    }

    /// What reached the server for each frame that went up, and every frame
    /// the bridge wrote back.
    struct Talk {
        seen: Vec<Seen>,
        written: Vec<serde_json::Value>,
    }

    impl Talk {
        /// The workspace header on the request that carried this frame id.
        fn workspace_on(&self, id: u64) -> Option<String> {
            let s = self.seen.iter().find(|s| serde_json::from_str::<serde_json::Value>(&s.body).is_ok_and(|b| b["id"] == id)).expect("that call went up");
            s.header("x-designless-workspace")
        }
    }

    fn notification(method: &str) -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "method": method })
    }

    fn tool_call(id: u64) -> serde_json::Value {
        serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": "less_whoami", "arguments": {} } })
    }

    fn roots_of(folders: &[&std::path::Path]) -> serde_json::Value {
        serde_json::json!({ "result": { "roots": folders.iter().map(|p| serde_json::json!({ "uri": uri(p) })).collect::<Vec<_>>() } })
    }

    /// Starts the bridge in `cwd` with `home` as its home, as `host` names
    /// itself and offering roots, sends its `initialize`, walks `steps`, and
    /// ends with tool call 99.
    fn talk(home: &std::path::Path, cwd: &std::path::Path, host: &str, steps: Vec<Step>) -> Talk {
        let ipc = private_dir("ipc");
        let sock = desktop(&ipc);
        let (url, seen) = upstream();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["proxy::a_bridge_in_its_own_process::child_bridge_entry", "--exact", "--nocapture", "--test-threads=1"])
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env(CHILD, "1")
            .env(PLACE, "1")
            .env("DESIGNLESS_BRIDGE_MODE", "anchored")
            .env("DESIGNLESS_IPC_SOCKET", &sock)
            .env("DESIGNLESS_MCP_URL", &url)
            .env("DESIGNLESS_EDITOR_URL", url.replace("/mcp", "/functions/v1/less-editor"))
            .env("DESIGNLESS_BRIDGE_LOG", "warn")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let (tx, written) = mpsc::channel::<serde_json::Value>();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                // The runner's own lines carry no JSON; the first reply follows its "test ... " prefix.
                if let Some(at) = line.find('{') {
                    let _ = tx.send(serde_json::from_str(&line[at..]).unwrap_or_else(|e| panic!("not JSON: {line:?} ({e})")));
                }
            }
        });
        let mut send = |f: &serde_json::Value| {
            stdin.write_all(format!("{f}\n").as_bytes()).unwrap();
            stdin.flush().unwrap();
        };
        let mut out = Talk { seen: Vec::new(), written: Vec::new() };
        let mut asks: Vec<serde_json::Value> = Vec::new();
        let init = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-06-18", "capabilities": { "roots": { "listChanged": true } }, "clientInfo": { "name": host, "version": "3.1" } } });
        let mut steps = steps;
        steps.insert(0, Step::Up(init));
        steps.push(Step::Up(tool_call(99)));
        for step in steps {
            match step {
                Step::Up(f) => {
                    send(&f);
                    let s = seen.recv_timeout(Duration::from_secs(20)).unwrap_or_else(|_| panic!("{f} never reached the server"));
                    assert_eq!(serde_json::from_str::<serde_json::Value>(&s.body).ok(), Some(f.clone()), "the server must see this frame next, and nothing else");
                    out.seen.push(s);
                    if f.get("id").is_some() {
                        let reply = written.recv_timeout(Duration::from_secs(20)).expect("a request is answered");
                        assert_eq!(reply["id"], f["id"], "{reply}");
                        assert!(reply.get("result").is_some(), "{reply}");
                        out.written.push(reply);
                    }
                }
                Step::Ask => {
                    let ask = written.recv_timeout(Duration::from_secs(5)).expect("the bridge asks for the roots");
                    assert_eq!(ask["method"], "roots/list", "{ask}");
                    out.written.push(ask.clone());
                    asks.push(ask);
                }
                Step::NoAsk => {
                    if let Ok(w) = written.recv_timeout(Duration::from_millis(1500)) {
                        panic!("nothing was owed, the bridge wrote {w}");
                    }
                }
                Step::Answer(n, body) => {
                    let mut f = serde_json::json!({ "jsonrpc": "2.0", "id": asks[n]["id"] });
                    for (k, v) in body.as_object().unwrap() {
                        f[k] = v.clone();
                    }
                    send(&f);
                }
                Step::Quiet(f) => send(&f),
            }
        }
        drop(stdin);
        assert!(child.wait().unwrap().success());
        assert!(seen.recv_timeout(Duration::from_millis(300)).is_err(), "the server saw a frame that was not to go up");
        assert!(written.recv_timeout(Duration::from_millis(300)).is_err(), "the bridge wrote a frame nothing was owed");
        let _ = std::fs::remove_dir_all(&ipc);
        out
    }

    fn uri(p: &std::path::Path) -> String {
        format!("file://{}", p.to_str().unwrap().replace(' ', "%20"))
    }

    fn project(home: &std::path::Path, name: &str) -> std::path::PathBuf {
        let p = home.join("Clients").join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn cursor_naming_its_root_sends_the_fingerprint_a_claude_code_session_there_sends() {
        let home = std::fs::canonicalize(private_dir("roots-home")).unwrap();
        let project = project(&home, "Acme Studio");
        // Claude Code started in the project: named by its own folder, never asked, as on main.
        let claude = talk(&home, &project, "claude-code", vec![Step::Up(notification("notifications/initialized")), Step::NoAsk]);
        let expected = crate::workspace::header_value_in(&home, &project, None).expect("the project names a workspace");
        for s in &claude.seen {
            assert_eq!(s.header("x-designless-workspace"), Some(expected.clone()), "{}", s.head);
        }
        assert!(claude.written.iter().all(|w| w.get("method").is_none()), "{:?}", claude.written);
        // Cursor started where nothing is named, naming the project as its root.
        let cursor = talk(&home, std::path::Path::new("/"), "Cursor", vec![
            Step::Up(notification("notifications/initialized")),
            Step::Ask,
            Step::Answer(0, roots_of(&[&project])),
        ]);
        assert_eq!(cursor.workspace_on(1), None, "nothing named before the host says");
        assert_eq!(cursor.workspace_on(99), Some(expected));
        assert!(!cursor.seen.iter().any(|s| s.head.to_ascii_lowercase().contains("acme") || s.body.to_ascii_lowercase().contains("acme")), "the folder never travels");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_call_between_the_ask_and_its_answer_names_no_workspace() {
        let home = std::fs::canonicalize(private_dir("roots-between")).unwrap();
        let (a, b) = (project(&home, "A"), project(&home, "B"));
        let t = talk(&home, std::path::Path::new("/"), "Cursor", vec![
            Step::Up(notification("notifications/initialized")),
            Step::Ask,
            Step::Up(tool_call(5)),
            Step::Answer(0, roots_of(&[&a])),
            Step::Up(tool_call(6)),
            Step::Up(notification("notifications/roots/list_changed")),
            Step::Ask,
            Step::Up(tool_call(7)),
            Step::Answer(1, roots_of(&[&b])),
        ]);
        assert_eq!(t.workspace_on(5), None, "asked, not yet answered");
        assert_eq!(t.workspace_on(6), crate::workspace::header_value_in(&home, &a, None));
        assert_eq!(t.workspace_on(7), None, "the roots changed: unknown until answered");
        assert_eq!(t.workspace_on(99), crate::workspace::header_value_in(&home, &b, None));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn no_answer_to_the_bridges_own_asks_ever_leaves_the_bridge() {
        let home = std::fs::canonicalize(private_dir("roots-late")).unwrap();
        let (a, b) = (project(&home, "Acme"), project(&home, "Other"));
        let t = talk(&home, std::path::Path::new("/"), "Cursor", vec![
            Step::Up(notification("notifications/initialized")),
            Step::Ask,
            Step::Up(notification("notifications/roots/list_changed")),
            Step::Ask,
            // The newest ask answers first; the older one answers last, late.
            Step::Answer(1, roots_of(&[&a])),
            Step::Answer(0, roots_of(&[&b])),
            // Repeated, an error, malformed.
            Step::Answer(1, roots_of(&[&b])),
            Step::Answer(0, serde_json::json!({ "error": { "code": -32603, "message": "late" } })),
            Step::Answer(1, serde_json::json!({ "result": "not an object" })),
            Step::Quiet(serde_json::json!({ "id": "designless-bridge-roots-1" })),
            Step::Quiet(serde_json::json!({ "jsonrpc": "2.0", "id": "designless-bridge-roots-42", "result": { "roots": [{ "uri": uri(&b) }] } })),
        ]);
        assert_eq!(t.workspace_on(99), crate::workspace::header_value_in(&home, &a, None), "only the newest ask's first answer named the folder");
        for s in &t.seen {
            let low = format!("{}{}", s.head, s.body).to_ascii_lowercase();
            assert!(!low.contains("acme") && !low.contains("other") && !low.contains("roots-late"), "a folder path left the bridge: {low}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cursor_naming_no_root_only_its_home_or_two_workspaces_sends_none() {
        let home = std::fs::canonicalize(private_dir("roots-none")).unwrap();
        let (a, b) = (project(&home, "A"), project(&home, "B"));
        let answers = [
            None,
            Some(serde_json::json!({ "result": { "roots": [] } })),
            Some(roots_of(&[&home])),
            Some(roots_of(&[&a, &b])),
            Some(serde_json::json!({ "error": { "code": -32601, "message": "Method not found" } })),
        ];
        for answer in answers {
            let mut steps = vec![Step::Up(notification("notifications/initialized")), Step::Ask];
            if let Some(body) = answer.clone() {
                steps.push(Step::Answer(0, body));
            }
            let t = talk(&home, std::path::Path::new("/"), "Cursor", steps);
            for s in &t.seen {
                assert_eq!(s.header("x-designless-workspace"), None, "{answer:?}: {}", s.head);
                assert!(s.header("x-designless-harness").is_some_and(|h| h.starts_with("cursor")), "the other facts still travel");
            }
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn codex_or_an_unknown_host_offering_roots_is_never_asked_and_sends_what_main_sends() {
        let home = std::fs::canonicalize(private_dir("roots-others")).unwrap();
        let project = project(&home, "Acme");
        let expected = crate::workspace::header_value_in(&home, &project, None).unwrap();
        for host in ["codex-mcp-client", "some-agent"] {
            let steps = || vec![Step::Up(notification("notifications/initialized")), Step::NoAsk, Step::Up(notification("notifications/roots/list_changed")), Step::NoAsk];
            let nowhere = talk(&home, std::path::Path::new("/"), host, steps());
            assert!(nowhere.seen.iter().all(|s| s.header("x-designless-workspace").is_none()), "{host}");
            let here = talk(&home, &project, host, steps());
            assert!(here.seen.iter().all(|s| s.header("x-designless-workspace") == Some(expected.clone())), "{host}");
            assert!(nowhere.written.iter().chain(&here.written).all(|w| w.get("method").is_none()), "{host}: only the replies owed");
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}
