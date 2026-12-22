//! The live canvas watcher: the stretch between turns that hooks cannot reach.
//!
//! Every line it prints on stdout wakes the agent, and a wake re-reads the
//! agent's whole conversation, so it prints ONLY when the user has given the
//! agent more to do than it was last told about. A request the server holds
//! for another session is not this agent's to do until its window passes.
//! Nothing else reaches stdout:
//! a desktop that cannot answer is written to stderr, where it is kept for
//! anyone looking and wakes nobody. One per session, enforced by the marker it
//! claims on start.
//!
//! Two ways to run it:
//!
//!   `inbox-watch --once <host-session-id>`  waits, prints once, exits. For a
//!       background command that reports when it exits: an idle canvas costs
//!       nothing however long it stays idle, and the exit IS the news.
//!   `inbox-watch <host-session-id>`          prints each time, never exits on
//!       its own. For a monitor that streams lines; the host caps such a watch
//!       and its expiry notice is a wake of its own.

use super::js::{self, J};
use super::marker::{self, BEAT_MS};
use super::probe::{self, Me, Probe, MISSED_HINT};
use super::Env;
use std::io::Write;
use std::sync::OnceLock;

/// The idle ladder, in beats: every beat under five minutes quiet, every 4th
/// under thirty, every 20th beyond. Any news resets it to the top.
const QUIET_LADDER: [(f64, u64); 2] = [(30.0 * 60_000.0, 20), (5.0 * 60_000.0, 4)];

/// The slowest the ladder may go while a person is at the machine: the middle
/// rung, once a minute.
const ACTIVE_CAP_BEATS: u64 = 4;

/// Polls in a row that must answer before blindness counts as news again, so
/// an accelerator that flaps is logged once, not once per cycle.
const HEALTHY_STREAK: u64 = 3;

/// How long one check may wait for the desktop. The hooks' 700 ms budget is
/// theirs: they run on every prompt and must not hold up the turn. The watcher
/// blocks nothing, so it waits as long as the desktop itself can take, which
/// bounds an inbox read at about 8 s (4 s to get the sign-in, 4 s for the
/// server) and then answers with the inbox or a refusal. A watcher held to
/// 700 ms read a desktop answering in 0.9 s as blind on every check and heard
/// nothing (measured 2026-10-09, on the release that shipped the one-shot).
/// It stays under one beat, so a slow answer never doubles a check.
pub const WATCH_BUDGET_MS: u64 = 10_000;
// Past the longest the desktop takes to answer, and inside one beat.
const _: () = assert!(WATCH_BUDGET_MS >= 8_000 && WATCH_BUDGET_MS < BEAT_MS);

/// How long the desktop may stay unanswering before a streaming watcher stands
/// down. Half an hour means the app is closed or the machine asleep; nobody is
/// editing, and the turn-boundary hook covers the person's return. A one-shot
/// watcher never stands down: its exit would wake the agent with nothing to do.
const STAND_DOWN_MS: f64 = 30.0 * 60_000.0;

pub fn poll_every_beats(quiet_ms: f64, active: bool) -> u64 {
    let every = QUIET_LADDER.iter().find(|(after, _)| quiet_ms >= *after).map(|(_, e)| *e).unwrap_or(1);
    // Presence caps the backoff; it never accelerates past what quiet earned.
    if active {
        every.min(ACTIVE_CAP_BEATS)
    } else {
        every
    }
}

/// Ask this beat? `active` is a parameter, never a file read from in here, so
/// this stays pure and its tests do not depend on who is using the machine.
pub fn should_poll(quiet_beats: u64, beat_ms: u64, active: bool) -> bool {
    quiet_beats % poll_every_beats((quiet_beats * beat_ms) as f64, active) == 0
}

/// What one canvas holds for this agent: edits nobody has taken, and notes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Work {
    /// Edits waiting for an agent to take them. An edit an agent has already
    /// taken is in its hands, often this agent's: counting it woke an agent
    /// for its own progress, and for edits an expired session's agent took and
    /// never finished. This is the count the server's own wait wakes on, so
    /// the watcher and the inbox agree on what is waiting. A request for a
    /// judgment that the server holds for another session counts once its
    /// window has passed, and not before.
    pub untaken: f64,
    /// Notes left on the canvas for this session. On a server that does not
    /// offer them, reading one does not take it, so a note in hand looks like
    /// a new one; only MORE notes than were seen are news.
    pub notes: f64,
    /// The canvas's newest edit number. Every new edit advances it and
    /// applying one does not, so it tells a new edit from an old one when the
    /// counts alone cannot: the agent applies what it was told while no
    /// watcher runs, and the next edit brings the count back to where it was.
    /// `None` from a server that does not say.
    pub seq: Option<f64>,
}

/// A number the row may or may not say.
fn said(v: Option<&J>) -> Option<f64> {
    if js::nullish(v) {
        None
    } else {
        Some(js::to_number(v)).filter(|v| v.is_finite())
    }
}

/// The newer of two numbers either of which may be unsaid.
fn newest(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Per canvas, what it holds for this session, as a value that changes only
/// when that work does. Canvases holding nothing for it are absent: items only
/// the user can act on, edits already in an agent's hands, and requests and
/// notes offered to another session. Read as a copy made this moment.
#[cfg_attr(not(test), allow(dead_code))]
pub fn work_of(sessions: &[J], me: &Me) -> Vec<(String, Work)> {
    work_of_copy(sessions, me, 0.0)
}

/// `work_of` for a copy `copy_age_ms` old. Where the server lists the
/// requests its printed line tells this session to take, those are its
/// requests, and no clock decides; a copy older than its list counts none.
pub fn work_of_copy(sessions: &[J], me: &Me, copy_age_ms: f64) -> Vec<(String, Work)> {
    let mut rows: Vec<(String, Work)> = sessions
        .iter()
        .filter_map(|s| {
            let n = |k: &str| js::num_or_zero(js::get(Some(s), k));
            let take = probe::pending_requests(s).map(|_| probe::served_take(s, me, copy_age_ms));
            let (untaken, seq) = match probe::pending_requests(s) {
                // A newer server counts value edits apart from requests. Only
                // the requests this session may take are its work, and only
                // theirs can make the newest number newer: one held for
                // another session is neither work nor news here until its
                // window passes, and then it is both.
                Some(requests) => {
                    // The seqs this session is told to take, as numbers.
                    let told: Vec<Option<f64>> = match &take {
                        Some(probe::Take::Listed(seqs)) => seqs.iter().map(|s| Some(*s)).collect(),
                        Some(probe::Take::Stale) => Vec::new(),
                        _ => requests.iter().filter(|r| probe::open_to(r, me)).map(|r| said(js::get(Some(r), "seq"))).collect(),
                    };
                    // The newest value number counts every note too, whoever
                    // holds it. A server that offers notes says the newest
                    // edit apart from them, null when there is none; one that
                    // does not is read whole, so a note may repeat what was
                    // told, and no edit is lost. Null beside value edits is a
                    // field the server does not send yet.
                    let edit = js::get(Some(s), "latest_edit_seq");
                    let says = edit.is_some() && probe::takeable_notes(s).is_some() && (!js::nullish(edit) || n("n_value_artefact") + n("n_value_undelivered") + n("n_page") <= 0.0);
                    let value = if says { said(edit) } else { said(js::get(Some(s), "latest_value_seq")) };
                    let seq = told.iter().copied().fold(value, newest);
                    (n("n_value_undelivered") + told.len() as f64, seq)
                }
                None => {
                    let undelivered = js::get(Some(s), "n_undelivered");
                    // A row from an older server does not say, and counts every edit
                    // as untaken, as the server's wait does for the same row.
                    let untaken = if js::nullish(undelivered) { n("n_page") + n("n_artefact") } else { js::num_or_zero(undelivered) };
                    (untaken, said(js::get(Some(s), "latest_seq")))
                }
            };
            // Notes are offered the same way: only those open to this session
            // are its work, and a newer one is news at the same count, after
            // an agent took the one before it. An older server's row counts
            // every note, taken or not.
            let seq = match probe::takeable_notes(s) {
                Some(notes) => notes.iter().filter(|x| probe::note_open_to(x, me)).map(|x| said(js::get(Some(x), "seq"))).fold(seq, newest),
                None => seq,
            };
            // A document a conversation holds: the server counts what it holds
            // for this session, every kind together, and that count is the
            // work; the newest number is read as above, so a note another
            // session took moves nothing here. None of it is this session's
            // when the count is nothing. The notes open to it keep their own
            // count inside that total, as on any row, so a note that opens to
            // it as its edit is taken is news at the same total.
            let notes = probe::notes_for(s, me);
            let w = match probe::held_for(s, me) {
                Some(takeable) => {
                    let notes = notes.min(takeable);
                    // The server's count holds the requests it may not have
                    // told this session to take: those leave it.
                    let untold = match (&take, probe::pending_requests(s)) {
                        (Some(probe::Take::Listed(seqs)), Some(requests)) => requests
                            .iter()
                            .filter(|r| !probe::declined_by_me(r, me) && !said(js::get(Some(r), "seq")).is_some_and(|q| seqs.contains(&q)))
                            .count() as f64,
                        (Some(probe::Take::Stale), Some(requests)) => requests.iter().filter(|r| !probe::declined_by_me(r, me)).count() as f64,
                        _ => 0.0,
                    };
                    Work { untaken: (takeable - notes - untold).max(0.0), notes, seq }
                }
                None => Work { untaken, notes, seq },
            };
            // NaN counts as nothing.
            if (w.untaken + w.notes).partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
                return None;
            }
            let id = js::get(Some(s), "session_id");
            Some((if js::nullish(id) { String::new() } else { js::to_string(id) }, w))
        })
        .collect();
    rows.sort_by(|a, b| js::utf16_cmp(&a.0, &b.0));
    rows
}

/// The rows of a copy older than the list beside their printed line.
pub fn stale_rows(sessions: &[J], me: &Me, copy_age_ms: f64) -> Vec<String> {
    sessions
        .iter()
        .filter(|s| probe::pending_requests(s).is_some() && probe::served_take(s, me, copy_age_ms) == probe::Take::Stale)
        .map(|s| {
            let id = js::get(Some(s), "session_id");
            if js::nullish(id) {
                String::new()
            } else {
                js::to_string(id)
            }
        })
        .collect()
}

/// What to record as told after a copy: what it holds for this session,
/// except that a stale row records nothing new, so what was told before it
/// stays told and the next fresh copy wakes only for more.
pub fn told_record(before: &[(String, Work)], now: &[(String, Work)], stale: &[String]) -> Vec<(String, Work)> {
    if stale.is_empty() {
        return now.to_vec();
    }
    let mut rows: Vec<(String, Work)> = now.iter().filter(|(id, _)| !stale.contains(id)).cloned().collect();
    for id in stale {
        if rows.iter().any(|(r, _)| r == id) {
            continue;
        }
        let was = before.iter().find(|(b, _)| b == id).map(|(_, w)| w);
        let is = now.iter().find(|(n, _)| n == id).map(|(_, w)| w);
        let w = match (was, is) {
            (Some(a), Some(b)) => Work { untaken: a.untaken.max(b.untaken), notes: a.notes.max(b.notes), seq: newest(a.seq, b.seq) },
            (Some(w), None) | (None, Some(w)) => w.clone(),
            (None, None) => continue,
        };
        rows.push((id.clone(), w));
    }
    rows.sort_by(|a, b| js::utf16_cmp(&a.0, &b.0));
    rows
}

/// One copy read for this session: the work it holds now, the slice to wake
/// on against `before`, and the record to keep as told. The hooks and the
/// watcher both call it, so they record the same thing.
pub fn told_of(sessions: &[J], me: &Me, copy_age_ms: f64, before: &[(String, Work)]) -> (Vec<String>, Vec<(String, Work)>) {
    let work = work_of_copy(sessions, me, copy_age_ms);
    let fresh = news(before, &work);
    let record = told_record(before, &work, &stale_rows(sessions, me, copy_age_ms));
    (fresh, record)
}

/// The canvases holding work the agent has not been told about: more of it
/// than `before` said, or, at the same count, a newer edit. Less is never
/// news: it is the agent's own work landing.
pub fn news(before: &[(String, Work)], now: &[(String, Work)]) -> Vec<String> {
    now.iter()
        .filter(|(id, w)| {
            let was = before.iter().find(|(b, _)| b == id).map(|(_, w)| w.clone()).unwrap_or_default();
            let newer = matches!((w.seq, was.seq), (Some(s), Some(b)) if s > b);
            w.untaken > was.untaken || w.notes > was.notes || newer
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// The slice: only the canvases with news, so a line never repeats what the
/// agent was told before or counts what is already in an agent's hands.
pub fn with_news(sessions: &[J], fresh: &[String]) -> Vec<J> {
    sessions
        .iter()
        .filter(|s| {
            let id = js::get(Some(s), "session_id");
            fresh.contains(&if js::nullish(id) { String::new() } else { js::to_string(id) })
        })
        .cloned()
        .collect()
}

/// `work_of` as the shape `marker::write_seen` keeps on disk.
pub fn seen_json(work: &[(String, Work)]) -> J {
    J::Arr(
        work.iter()
            .map(|(id, w)| J::Arr(vec![J::Str(id.clone()), J::Num(w.untaken), J::Num(w.notes), w.seq.map(J::Num).unwrap_or(J::Null)]))
            .collect(),
    )
}

/// The shape on disk read back. Anything unreadable is nothing seen.
pub fn seen_from_json(v: Option<&J>) -> Vec<(String, Work)> {
    let Some(J::Arr(rows)) = v else { return Vec::new() };
    rows.iter()
        .filter_map(|r| match r {
            J::Arr(f) if f.len() == 3 || f.len() == 4 => Some((
                js::to_string(f.first()),
                Work {
                    untaken: js::num_or_zero(f.get(1)),
                    notes: js::num_or_zero(f.get(2)),
                    seq: match f.get(3) {
                        Some(J::Num(n)) if n.is_finite() => Some(*n),
                        _ => None,
                    },
                },
            )),
            _ => None,
        })
        .collect()
}

/// The state carried from one poll to the next.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    /// The last answer the desktop gave, or what the agent was last told.
    pub seen: Vec<(String, Work)>,
    pub healthy: u64,
    pub blind: bool,
    pub blind_since: Option<f64>,
    /// This session's own name, when its host says it: whose requests are
    /// this watcher's work. Fixed for the watcher's life.
    pub name: Option<String>,
}

/// What one poll says, and to whom.
#[derive(Clone, Debug, PartialEq)]
pub enum Voice {
    Silent,
    /// For the log only (stderr): wakes nobody.
    Log(String),
    /// For the agent (stdout): a wake.
    Wake(String),
}

/// One poll's decision, pure: what to say and the next state.
pub fn step(probe: &Probe, prev: &State, cwd: &str, now: f64) -> (Voice, State) {
    if let Some(unknown) = &probe.unknown {
        let blind_since = prev.blind_since.or(Some(now));
        // Latched on the FACT, not the reason: an unreachable desktop does not
        // fail the same way twice, so a reason-keyed latch spoke every poll.
        // What was seen is kept: nothing new was learned.
        if prev.blind {
            return (Voice::Silent, State { blind_since, healthy: 0, ..prev.clone() });
        }
        // Not a wake. The watcher is the one that could not see, and it keeps
        // looking; the hooks still read the inbox the moment the user types.
        return (
            Voice::Log(format!("Designless watcher: the quick check did not answer ({unknown}); still watching. {MISSED_HINT}")),
            State { blind: true, blind_since, healthy: 0, ..prev.clone() },
        );
    }
    let healthy = prev.healthy + 1;
    let recovered = healthy >= HEALTHY_STREAK;
    let me = Me { name: prev.name.clone(), now };
    let copy_age_ms = probe.age_at(now);
    let (fresh, seen) = told_of(&probe.sessions, &me, copy_age_ms, &prev.seen);
    let next = State {
        seen,
        healthy,
        blind: if recovered { false } else { prev.blind },
        blind_since: if recovered { None } else { prev.blind_since },
        name: prev.name.clone(),
    };
    if fresh.is_empty() {
        return (Voice::Silent, next);
    }
    let slice = with_news(&probe.sessions, &fresh);
    let opts = probe::Opts { include_attention: false, attn_dark: None, watcher_live: true, me, copy_age_ms };
    let text = probe::summarize_inbox(&slice, cwd, opts);
    if text.is_empty() {
        return (Voice::Silent, next);
    }
    (Voice::Wake(format!("Designless canvas: {text}")), next)
}

/// Has the desktop been unanswering long enough that watching is pointless?
/// Asks whether it is blind NOW, never whether it ever was.
pub fn should_stand_down(state: &State, now: f64, after_ms: f64) -> bool {
    match state.blind_since {
        Some(t) if state.blind && t != 0.0 => now - t >= after_ms,
        _ => false,
    }
}

/// The one-shot's last words: the news, and how to keep watching after it.
pub fn once_line(wake: &str, watcher: &str, session: &str) -> String {
    format!(
        "{wake} Once they are applied, start the watcher again the same way, as a background command labelled \
\"Designless Agent\": {watcher} --once {session}"
    )
}

/// The command line after the subcommand: `--once` anywhere, and the first
/// other word is the session.
pub fn parse_args(args: &[String]) -> (Option<&str>, bool) {
    let once = args.iter().any(|a| a == "--once");
    (args.iter().map(String::as_str).find(|a| !a.starts_with("--")), once)
}

/// Has the process that started the watcher gone? A watcher started already
/// orphaned (parent 1) has no such signal and keeps going.
pub fn left_behind(started_under: i32, now_under: i32) -> bool {
    started_under != 1 && now_under != started_under
}

/// The host the watcher belongs to, when the host names itself: Claude Code
/// sets `CLAUDE_PID` for everything it starts. The shell that started a
/// watcher can outlive the host (re-parented, not killed), so the parent
/// check alone misses a host that is gone. Other hosts say nothing here.
pub fn host_pid(value: Option<&str>) -> Option<i32> {
    value.and_then(|v| v.trim().parse::<i32>().ok()).filter(|pid| *pid > 1)
}

/// Is that host gone? Only a definite "no such process" counts: a process we
/// may not signal is still alive, and no host named is never gone.
pub fn host_gone(pid: Option<i32>) -> bool {
    let Some(pid) = pid else { return false };
    // SAFETY: signal 0 checks existence and delivers nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

static MARKER: OnceLock<std::ffi::CString> = OnceLock::new();

extern "C" fn on_signal(_: libc::c_int) {
    // Only async-signal-safe calls in here: unlink and _exit.
    if let Some(p) = MARKER.get() {
        unsafe {
            libc::unlink(p.as_ptr());
        }
    }
    unsafe { libc::_exit(0) }
}

fn say(line: &str) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_ok()
}

/// stderr, best effort: a log line that cannot be written is not a reason to
/// stop watching.
fn log(line: &str) {
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(format!("{} {line}\n", js::iso_string(js::now_ms())).as_bytes()).and_then(|_| err.flush());
}

pub async fn run(args: &[String], env: &Env) -> i32 {
    let (session, once) = parse_args(args);
    let Some(sid_text) = session.filter(|s| !s.is_empty()) else {
        say("Designless watcher: no session id was passed, so it did not start.\n");
        return 0;
    };
    let sid = J::Str(sid_text.to_string());
    if !marker::arm(&env.home, &sid, js::now_ms()) {
        // Already covered. A second watcher would double every wake.
        say("Designless watcher: one is already running for this session.\n");
        return 0;
    }
    // Whatever line came before this watcher, it answers.
    marker::take_line(&env.home, &sid);
    let cwd = js::process_cwd().unwrap_or_default();
    if let Ok(c) = std::ffi::CString::new(marker::marker_path(&env.home, &sid)) {
        let _ = MARKER.set(c);
    }
    for sig in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the handler only calls async-signal-safe functions.
        unsafe {
            libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t);
        }
    }
    // The process that started this one. When it is gone the session that
    // wanted the watch is gone too, and nobody is left to hear it.
    // SAFETY: getppid is infallible and thread-safe.
    let parent = unsafe { libc::getppid() };
    let orphaned = || left_behind(parent, unsafe { libc::getppid() });
    // The host itself, when it names itself: checked before each look, so a
    // watcher whose host is gone stops without another read of the desktop.
    let host = host_pid(std::env::var("CLAUDE_PID").ok().as_deref());
    let stop = || {
        marker::disarm(&env.home, &sid);
        0
    };

    // Start from what this session was last told, by a hook or by the watcher
    // before this one, so the same work never wakes the agent twice. Its own
    // name says which held requests are its work; with none, only open ones are.
    let mut state = State {
        seen: seen_from_json(marker::read_seen(&env.home, &sid).as_ref()),
        name: crate::identity::own_session_name(sid_text),
        ..Default::default()
    };
    // Beats since anything was news. Drives the ladder, and nothing else.
    let mut quiet_beats: u64 = 0;
    loop {
        let beat_started = std::time::Instant::now();
        // Nobody is left to wake: leave quietly and free the session.
        if host_gone(host) {
            return stop();
        }
        // Presence is read on every beat, so a return to the machine is
        // answered on the next one.
        let active = marker::host_is_active(&env.home, js::now_ms(), marker::ACTIVE_WINDOW_MS);
        if should_poll(quiet_beats, BEAT_MS, active) {
            let probe = probe::probe_inbox_within(WATCH_BUDGET_MS).await;
            let (voice, next) = step(&probe, &state, &cwd, js::now_ms());
            if probe.unknown.is_none() && next.seen != state.seen {
                marker::write_seen(&env.home, &sid, seen_json(&next.seen), js::now_ms());
            }
            state = next;
            match voice {
                Voice::Wake(line) => {
                    let line = if once { once_line(&line, &env.watcher, sid_text) } else { line };
                    let said = say(&format!("{line}\n"));
                    if said && once {
                        // The line asks for the next watcher, so it is the ask
                        // for the turn its exit starts. Written before the
                        // exit, so it is on disk before that turn's first call.
                        super::events::note_watchers_line(&env.home, Some(&sid));
                    }
                    if !said || once {
                        return stop();
                    }
                    quiet_beats = 0;
                }
                Voice::Log(line) => {
                    log(&line);
                    quiet_beats += 1;
                }
                Voice::Silent => quiet_beats += 1,
            }
            // In silence. A one-shot never stands down: its exit is a wake.
            if !once && should_stand_down(&state, js::now_ms(), STAND_DOWN_MS) {
                return stop();
            }
        } else {
            quiet_beats += 1;
        }
        if orphaned() {
            return stop();
        }
        // The beat never slows: a stale marker frees the session to a second
        // watcher, and a crash that stops beating frees it instead of locking it.
        marker::beat(&env.home, &sid, js::now_ms());
        // A slow check spends part of the beat; the rest is slept, so the
        // cadence holds whatever the desktop takes.
        let beat = std::time::Duration::from_millis(BEAT_MS);
        tokio::time::sleep(beat.saturating_sub(beat_started.elapsed())).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: f64 = 60_000.0;
    fn cwd() -> String {
        js::process_cwd().unwrap()
    }
    fn sessions(v: &str) -> Probe {
        Probe { sessions: js::parse(v).map(|j| if let J::Arr(a) = j { a } else { vec![] }).unwrap(), ..Default::default() }
    }
    fn blind(r: &str) -> Probe {
        Probe { unknown: Some(r.into()), ..Default::default() }
    }
    /// The work as a session with no name sees it, now. Every row pinned here
    /// without requests is from a server that holds none, so anyone reads it
    /// the same way.
    fn work_of(s: &[J]) -> Vec<(String, Work)> {
        super::work_of(s, &Me::default())
    }

    #[test]
    fn a_note_held_for_another_session_or_taken_is_no_newer_edit_here() {
        // The row's newest value number counts every note's too, whoever holds
        // it; the newest edit number leaves notes out.
        let me = Me { name: Some("claude:fdd5f4f9".into()), now: js::now_ms() };
        let told = vec![("a".to_string(), Work { untaken: 1.0, notes: 0.0, seq: Some(7.0) })];
        let row = |value: u32, edit: u32, notes: &str| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":{value},"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":{value},"latest_edit_seq":{edit},"requests":[],"n_annotation":1,"notes":{notes}}}]"#
            ))
        };
        let offered = |to: &str| format!(r#"[{{"seq":9,"offered_to":"{to}","offered_until":"2999-01-01T00:00:00.000Z"}}]"#);
        let none = Vec::<String>::new();
        assert_eq!(news(&told, &super::work_of(&row(9, 7, &offered("codex:9f8e7d6c")).sessions, &me)), none);
        assert_eq!(news(&told, &super::work_of(&row(9, 7, "[]").sessions, &me)), none, "a note an agent has taken");
        assert_eq!(news(&told, &super::work_of(&row(9, 7, &offered("claude:fdd5f4f9")).sessions, &me)), vec!["a".to_string()], "a note offered to it");
        // Edit 7 is applied and edit 10 comes while the note is still held
        // elsewhere: what was seen beside the held note keeps its number, so
        // the new edit is news.
        let seen = super::work_of(&row(9, 7, &offered("codex:9f8e7d6c")).sessions, &me);
        assert_eq!(news(&seen, &super::work_of(&row(10, 10, &offered("codex:9f8e7d6c")).sessions, &me)), vec!["a".to_string()], "a newer edit beside it");
    }

    #[test]
    fn a_server_with_no_edit_beside_its_requests_says_so() {
        // One request open to anyone; the newest value number is a note an
        // agent has taken.
        let me = Me { name: Some("claude:fdd5f4f9".into()), now: js::now_ms() };
        let row = |edit: &str| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":9,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":9,{edit}"requests":[{{"seq":5,"kind":"fit_slide","offered_to":null,"offered_until":null}}],"n_annotation":1,"notes":[]}}]"#
            ))
        };
        let told = vec![("a".to_string(), Work { untaken: 1.0, notes: 0.0, seq: Some(5.0) })];
        assert_eq!(news(&told, &super::work_of(&row(r#""latest_edit_seq":null,"#).sessions, &me)), Vec::<String>::new());
        // A server that does not say reads the value number whole: a note may
        // repeat what was told, and no edit is lost.
        assert_eq!(super::work_of(&row("").sessions, &me)[0].1.seq, Some(9.0));
        let held = sessions(
            r#"[{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":9,"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":9,"requests":[],"n_annotation":1,"notes":[{"seq":9,"offered_to":"codex:9f8e7d6c","offered_until":"2999-01-01T00:00:00.000Z"}]}]"#,
        );
        assert_eq!(super::work_of(&held.sessions, &me)[0].1.seq, Some(9.0));
    }

    #[test]
    fn a_note_it_declined_never_wakes_this_session_and_still_wakes_the_rest() {
        // Its offer ends and the note opens to every session: news to each
        // session that did not decline it, and none to the one that did.
        let me = Me { name: Some("claude:fdd5f4f9".into()), now: js::now_ms() };
        let other = Me { name: Some("codex:9f8e7d6c".into()), now: js::now_ms() };
        let row = |notes: &str| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":0,"latest_seq":9,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"latest_edit_seq":null,"requests":[],"n_annotation":1,"notes":{notes}}}]"#
            ))
        };
        let held = row(r#"[{"seq":9,"offered_to":"claude:fdd5f4f9","offered_until":"2999-01-01T00:00:00.000Z","declined_by":[]}]"#);
        let opened = row(r#"[{"seq":9,"offered_to":null,"offered_until":null,"declined_by":["claude:fdd5f4f9"]}]"#);
        let before = super::work_of(&held.sessions, &other);
        assert_eq!(news(&before, &super::work_of(&opened.sessions, &other)), vec!["a".to_string()], "open to it now");
        assert_eq!(super::work_of(&opened.sessions, &me), Vec::<(String, Work)>::new(), "not this session's work");
        assert_eq!(news(&[], &super::work_of(&opened.sessions, &me)), Vec::<String>::new(), "no wake");
    }

    #[test]
    fn no_newest_edit_beside_value_edits_is_a_server_that_does_not_say() {
        // A route may write null for a field its database does not send yet.
        let me = Me { name: Some("claude:fdd5f4f9".into()), now: js::now_ms() };
        let row = |value: u32| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":{value},"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":{value},"latest_edit_seq":null,"requests":[],"n_annotation":1,"notes":[{{"seq":9,"offered_to":"codex:9f8e7d6c","offered_until":"2999-01-01T00:00:00.000Z"}}]}}]"#
            ))
        };
        let seen = super::work_of(&row(9).sessions, &me);
        assert_eq!(seen[0].1.seq, Some(9.0));
        assert_eq!(news(&seen, &super::work_of(&row(10).sessions, &me)), vec!["a".to_string()], "edit 10 at the same count");
    }

    // ── requests held for a session ──
    const ME: &str = "claude:0a1b2c3d";
    const OTHER: &str = "codex:9f8e7d6c";
    /// A fixed now, and a request window that ends five minutes after it.
    const T: f64 = 1_800_000_000_000.0;
    const SOON: Option<f64> = Some(T + 5.0 * MIN);

    /// A row from a server that holds requests: `value` value edits waiting,
    /// the newest numbered `value_seq`, and the requests as given. The older
    /// fields count everything, as that server sends them, so a reader that
    /// fell back to them would count the held requests too.
    fn held_row(value: u32, value_seq: Option<u32>, requests: &[(u32, Option<&str>, Option<f64>)]) -> Probe {
        let quoted = |v: Option<String>| v.map(|v| format!("\"{v}\"")).unwrap_or_else(|| "null".into());
        let list: Vec<String> = requests
            .iter()
            .map(|(seq, to, until)| {
                format!(
                    r#"{{"seq":{seq},"kind":"fit_slide","offered_to":{},"offered_until":{}}}"#,
                    quoted(to.map(str::to_string)),
                    quoted(until.map(js::iso_string))
                )
            })
            .collect();
        let all = value + requests.len() as u32;
        let latest = requests.iter().map(|r| r.0).chain(value_seq).max();
        sessions(&format!(
            r#"[{{"session_id":"a","title":"Deck","n_artefact":{all},"n_undelivered":{all},"latest_seq":{},"n_value_artefact":{value},"n_value_undelivered":{value},"latest_value_seq":{},"requests":[{}]}}]"#,
            latest.map_or("null".into(), |v| v.to_string()),
            value_seq.map_or("null".into(), |v| v.to_string()),
            list.join(",")
        ))
    }
    fn as_session(name: Option<&str>) -> State {
        State { name: name.map(str::to_string), ..Default::default() }
    }
    const CLAIM_LINE: &str = "1 request(s) on \"Deck\" are for this session: take them now with less_canvas_ops action 'claim' (the claim shows the pages and how each is settled), then ack each applied.";

    #[test]
    fn a_request_held_for_this_session_is_its_work_and_wakes_it() {
        let p = held_row(0, None, &[(7, Some(ME), SOON)]);
        assert_eq!(super::work_of(&p.sessions, &Me { name: Some(ME.into()), now: T }), vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: Some(7.0) })]);
        let v = step(&p, &as_session(Some(ME)), &cwd(), T).0;
        let line = wake(&v).unwrap();
        assert!(line.starts_with(&format!("Designless canvas: {CLAIM_LINE}")), "{line}");
        assert!(!line.contains("edit(s) are waiting"), "a request is not a value edit: {line}");
        assert!(!line.contains('\u{2014}'));
    }

    #[test]
    fn a_request_held_for_another_session_wakes_nobody_until_its_window_passes() {
        let p = held_row(0, None, &[(7, Some(OTHER), SOON)]);
        for name in [Some(ME), None] {
            let (v, st) = step(&p, &as_session(name), &cwd(), T);
            assert_eq!(v, Voice::Silent, "{name:?}");
            assert_eq!(st.seen, vec![], "neither work nor news here: {name:?}");
            // The same request once its window has passed: anyone's, and news.
            let (v, st) = step(&p, &st, &cwd(), T + 5.0 * MIN);
            let line = wake(&v).unwrap_or_else(|| panic!("{name:?}"));
            assert!(line.contains(CLAIM_LINE), "{line}");
            assert_eq!(st.seen, vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: Some(7.0) })]);
        }
    }

    #[test]
    fn a_request_offered_to_nobody_is_like_one_offered_to_this_session() {
        let p = held_row(0, None, &[(7, None, None)]);
        for name in [Some(ME), None] {
            let line = wake(&step(&p, &as_session(name), &cwd(), T).0).map(str::to_string);
            assert!(line.as_deref().is_some_and(|l| l.contains(CLAIM_LINE)), "{name:?}: {line:?}");
        }
    }

    #[test]
    fn a_session_with_no_name_waits_out_every_window() {
        // Its host does not say who it is, so it cannot be the session a request is held for.
        let p = held_row(0, None, &[(7, Some(ME), SOON)]);
        assert_eq!(step(&p, &as_session(None), &cwd(), T).0, Voice::Silent);
        assert!(wake(&step(&p, &as_session(None), &cwd(), T + 6.0 * MIN).0).is_some());
    }

    #[test]
    fn a_value_edit_beside_a_held_request_says_only_the_edit() {
        let p = held_row(1, Some(5), &[(6, Some(OTHER), SOON)]);
        let (v, st) = step(&p, &as_session(Some(ME)), &cwd(), T);
        let line = wake(&v).unwrap();
        assert!(line.starts_with("Designless canvas: 1 edit(s) are waiting on the Designless app for \"Deck\"."), "{line}");
        assert!(!line.contains("request(s)"), "{line}");
        assert_eq!(st.seen, vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: Some(5.0) })], "the held request is not counted, nor its number");
    }

    #[test]
    fn a_newer_request_open_to_this_session_is_news_at_the_same_count_and_one_held_elsewhere_is_not() {
        // Told about one piece of work numbered 5, and that work since done.
        let told = State { seen: vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: Some(5.0) })], name: Some(ME.into()), ..Default::default() };
        let mine = held_row(0, Some(5), &[(6, Some(ME), SOON)]);
        assert!(wake(&step(&mine, &told, &cwd(), T).0).is_some_and(|l| l.contains(CLAIM_LINE)));
        // One value edit still waiting, numbered 5, and a newer request held elsewhere.
        let elsewhere = held_row(1, Some(5), &[(6, Some(OTHER), SOON)]);
        assert_eq!(step(&elsewhere, &told, &cwd(), T).0, Voice::Silent);
        // Its window passes: now it is this session's too.
        assert!(wake(&step(&elsewhere, &told, &cwd(), T + 5.0 * MIN).0).is_some_and(|l| l.contains(CLAIM_LINE)));
    }

    #[test]
    fn a_row_that_says_only_half_of_it_is_read_as_before() {
        let me = Me { name: Some(ME.into()), now: T };
        let held = r#"{"seq":9,"kind":"look_slides","offered_to":"codex:9f8e7d6c","offered_until":"2999-01-01T00:00:00.000Z"}"#;
        for row in [
            format!(r#"[{{"session_id":"a","n_artefact":2,"n_undelivered":2,"latest_seq":9,"requests":[{held}]}}]"#),
            format!(r#"[{{"session_id":"a","n_artefact":2,"n_undelivered":2,"latest_seq":9,"n_value_undelivered":"1","requests":[{held}]}}]"#),
            r#"[{"session_id":"a","n_artefact":2,"n_undelivered":2,"latest_seq":9,"n_value_undelivered":1,"requests":null}]"#.to_string(),
        ] {
            assert_eq!(super::work_of(&sessions(&row).sessions, &me), vec![("a".into(), Work { untaken: 2.0, notes: 0.0, seq: Some(9.0) })], "{row}");
        }
    }

    #[test]
    fn the_seen_record_keeps_its_shape_and_holds_this_sessions_own_work() {
        let p = held_row(2, Some(4), &[(5, Some(ME), SOON), (6, Some(OTHER), SOON), (3, None, None)]);
        let w = super::work_of(&p.sessions, &Me { name: Some(ME.into()), now: T });
        assert_eq!(w, vec![("a".into(), Work { untaken: 4.0, notes: 0.0, seq: Some(5.0) })]);
        assert_eq!(js::stringify(&seen_json(&w)), r#"[["a",4,0,5]]"#);
        assert_eq!(seen_from_json(Some(&seen_json(&w))), w);
    }

    // ── a document a conversation holds ──
    // The server keeps every offer null now and puts `hold` on a row a hold
    // has touched. The desktop's one cached read names no session, so the
    // hold says per session what the document holds for it: n_takeable_for
    // keyed by session name, n_takeable_others for any other session.
    const MAKER: &str = "claude:5e5e5e5e";
    /// The 28 Nov case: two requests on a document, both offered to nobody,
    /// with the hold's own counts for each session as the server gives them.
    fn held_doc(state: &str, takeable_for: &str, others: u32) -> Probe {
        sessions(&format!(
            r#"[{{"session_id":"a","title":"Deck","n_artefact":2,"n_undelivered":2,"latest_seq":12,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"latest_edit_seq":null,"n_annotation":0,"notes":[],"requests":[{{"seq":11,"kind":"look_slides","offered_to":null,"offered_until":null}},{{"seq":12,"kind":"fit_slide","offered_to":null,"offered_until":null}}],"hold":{{"state":"{state}","may_take":false,"until":null,"ended":null,"waits_for_person":false,"words":"Another conversation is making this document.","n_waiting":2,"n_takeable":0,"n_takeable_for":{takeable_for},"n_takeable_others":{others}}}}}]"#
        ))
    }
    const TWO_LINE: &str = "2 request(s) on \"Deck\" are for this session";

    #[test]
    fn a_held_documents_requests_never_wake_a_session_the_hold_does_not_admit() {
        let p = held_doc("held", &format!(r#"{{"{MAKER}":2}}"#), 0);
        for name in [Some(ME), None] {
            let mut st = as_session(name);
            // The watcher that exits on a wake is restarted from what it saw:
            // no number of restarts may wake it for work it cannot take.
            for _ in 0..3 {
                let (v, next) = step(&p, &st, &cwd(), T);
                assert_eq!(v, Voice::Silent, "{name:?}");
                assert_eq!(next.seen, vec![], "neither work nor news: {name:?}");
                st = next;
            }
            assert_eq!(probe::summarize_inbox(&p.sessions, "/tmp", probe::Opts { me: Me { name: name.map(str::to_string), now: T }, ..probe::Opts::default() }), "", "the hook says nothing: {name:?}");
        }
    }

    #[test]
    fn a_held_documents_requests_wake_its_member_once() {
        let p = held_doc("held", &format!(r#"{{"{MAKER}":2}}"#), 0);
        let (v, st) = step(&p, &as_session(Some(MAKER)), &cwd(), T);
        assert!(wake(&v).is_some_and(|l| l.contains(TWO_LINE)), "{v:?}");
        assert_eq!(st.seen, vec![("a".into(), Work { untaken: 2.0, notes: 0.0, seq: Some(12.0) })]);
        assert_eq!(step(&p, &st, &cwd(), T).0, Voice::Silent, "the same work again");
    }

    #[test]
    fn when_the_hold_ends_its_requests_wake_the_sessions_it_now_admits_once() {
        // Held for the maker: the opener is silent.
        let held = held_doc("held", &format!(r#"{{"{MAKER}":2}}"#), 0);
        let (v, st) = step(&held, &as_session(Some(ME)), &cwd(), T);
        assert_eq!(v, Voice::Silent);
        // The hold ends; this session opened the document, so it is admitted now.
        let ended = held_doc("ended", &format!(r#"{{"{MAKER}":2,"{ME}":2}}"#), 0);
        let (v, st) = step(&ended, &st, &cwd(), T + 10.0 * MIN);
        assert!(wake(&v).is_some_and(|l| l.contains(TWO_LINE)), "{v:?}");
        assert_eq!(step(&ended, &st, &cwd(), T + 11.0 * MIN).0, Voice::Silent, "once");
        // A session that never opened it is still not admitted after the end.
        assert_eq!(step(&ended, &as_session(Some(OTHER)), &cwd(), T + 10.0 * MIN).0, Voice::Silent);
    }

    #[test]
    fn after_the_persons_retry_the_row_carries_no_hold_and_wakes_any_session_once() {
        let held = held_doc("held", &format!(r#"{{"{MAKER}":2}}"#), 0);
        let (_, st) = step(&held, &as_session(Some(OTHER)), &cwd(), T);
        // Retry: no hold on the row, read exactly as before.
        let open = sessions(r#"[{"session_id":"a","title":"Deck","n_artefact":2,"n_undelivered":2,"latest_seq":12,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"latest_edit_seq":null,"n_annotation":0,"notes":[],"requests":[{"seq":11,"kind":"look_slides","offered_to":null,"offered_until":null},{"seq":12,"kind":"fit_slide","offered_to":null,"offered_until":null}]}]"#);
        let (v, st) = step(&open, &st, &cwd(), T + MIN);
        assert!(wake(&v).is_some_and(|l| l.contains(TWO_LINE)), "{v:?}");
        assert_eq!(step(&open, &st, &cwd(), T + 2.0 * MIN).0, Voice::Silent);
    }

    #[test]
    fn a_held_documents_value_edits_and_notes_follow_its_hold() {
        // An edit and a note on a held document: the server's count for each
        // session decides, not the document's totals.
        let p = |takeable_for: &str| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":2,"n_undelivered":1,"latest_seq":9,"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":8,"latest_edit_seq":8,"requests":[],"n_annotation":1,"notes":[{{"seq":9,"offered_to":null,"offered_until":null}}],"hold":{{"state":"held","may_take":false,"n_waiting":2,"n_takeable":0,"n_takeable_for":{takeable_for},"n_takeable_others":0}}}}]"#
            ))
        };
        let held = p(&format!(r#"{{"{MAKER}":2}}"#));
        assert_eq!(step(&held, &as_session(Some(ME)), &cwd(), T).0, Voice::Silent);
        let (v, st) = step(&held, &as_session(Some(MAKER)), &cwd(), T);
        assert!(wake(&v).is_some_and(|l| l.contains("1 edit(s) are waiting")), "{v:?}");
        assert_eq!(st.seen, vec![("a".into(), Work { untaken: 1.0, notes: 1.0, seq: Some(9.0) })], "the hold's two: its edit, and its note counted as a note");
    }

    #[test]
    fn a_newer_note_another_member_took_is_no_news_beside_an_edit_already_told() {
        // One edit, numbered 8, for this member; told once.
        let row = |latest: u32, notes: &str, n_annotation: u32| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":{latest},"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":{latest},"latest_edit_seq":8,"requests":[],"n_annotation":{n_annotation},"notes":{notes},"hold":{{"state":"held","may_take":false,"n_waiting":1,"n_takeable":0,"n_takeable_for":{{"{MAKER}":1,"{ME}":1}},"n_takeable_others":0}}}}]"#
            ))
        };
        let (v, st) = step(&row(8, "[]", 0), &as_session(Some(MAKER)), &cwd(), T);
        assert!(wake(&v).is_some(), "{v:?}");
        // Another member is sent a note, numbered 10, and takes it before the
        // next poll: the document's newest number moves, this session's work does not.
        let (v, st) = step(&row(10, "[]", 1), &st, &cwd(), T + MIN);
        assert_eq!(v, Voice::Silent, "the same edit again");
        // A note still waiting for this member is news.
        let open = r#"[{"seq":11,"offered_to":null,"offered_until":null,"declined_by":[]}]"#;
        let both = sessions(&js::stringify(&J::Arr(row(11, open, 1).sessions.into_iter().map(|mut r| {
            if let J::Obj(m) = &mut r {
                for (k, v) in m.iter_mut() {
                    if k == "hold" { *v = js::parse(&format!(r#"{{"state":"held","may_take":false,"n_takeable_for":{{"{MAKER}":2}},"n_takeable_others":0}}"#)).unwrap(); }
                }
            }
            r
        }).collect())));
        assert!(wake(&step(&both, &st, &cwd(), T + 2.0 * MIN).0).is_some(), "a newer note for it");
    }

    #[test]
    fn a_note_that_opens_to_a_member_is_news_when_its_edit_was_taken_at_the_same_count() {
        // This member's edit 10 waits; note 9 is held for the other member.
        let row = |edits: u32, edit_seq: &str, note: &str| {
            sessions(&format!(
                r#"[{{"session_id":"a","title":"Deck","n_artefact":{edits},"n_undelivered":{edits},"latest_seq":10,"n_value_artefact":{edits},"n_value_undelivered":{edits},"latest_value_seq":10,"latest_edit_seq":{edit_seq},"requests":[],"n_annotation":1,"notes":[{{"seq":9,{note},"declined_by":[]}}],"hold":{{"state":"held","may_take":false,"n_waiting":2,"n_takeable":0,"n_takeable_for":{{"{MAKER}":1,"{ME}":1}},"n_takeable_others":0}}}}]"#
            ))
        };
        let leased = format!(r#""offered_to":"{MAKER}","offered_until":"2999-01-01T00:00:00.000Z""#);
        let (v, st) = step(&row(1, "10", &leased), &as_session(Some(ME)), &cwd(), T);
        assert!(wake(&v).is_some_and(|l| l.contains("1 edit(s) are waiting")), "{v:?}");
        // It takes the edit; the other member's lease on the note ends. Still
        // one piece of work for it, the newest number no newer: the note is news.
        let opened = row(0, "null", r#""offered_to":null,"offered_until":null"#);
        let (v, st) = step(&opened, &st, &cwd(), T + MIN);
        assert!(wake(&v).is_some(), "a note now open to it: {v:?}");
        assert_eq!(step(&opened, &st, &cwd(), T + 2.0 * MIN).0, Voice::Silent, "once");
    }

    /// A held document with a value edit (12) beside a request (11) the
    /// maker declined; `declined` is the request's declined_by as the server
    /// sends it, or None for a server that does not say.
    fn declined_doc(declined: Option<&str>) -> Probe {
        let by = declined.map(|d| format!(r#","declined_by":{d}"#)).unwrap_or_default();
        sessions(&format!(
            r#"[{{"session_id":"a","title":"Deck","n_artefact":2,"n_undelivered":2,"latest_seq":12,"n_value_artefact":1,"n_value_undelivered":1,"latest_value_seq":12,"latest_edit_seq":12,"n_annotation":0,"notes":[],"requests":[{{"seq":11,"kind":"fit_slide","offered_to":null,"offered_until":null{by}}}],"hold":{{"state":"held","may_take":false,"n_waiting":2,"n_takeable":0,"n_takeable_for":{{"{MAKER}":1,"{ME}":2}},"n_takeable_others":0}}}}]"#
        ))
    }

    #[test]
    fn a_member_that_declined_a_request_is_told_of_the_new_edit_only() {
        let p = declined_doc(Some(&format!(r#"["{MAKER}"]"#)));
        let (v, st) = step(&p, &as_session(Some(MAKER)), &cwd(), T);
        let line = wake(&v).unwrap_or_else(|| panic!("{v:?}"));
        assert!(line.contains("1 edit(s) are waiting"), "{line}");
        assert!(!line.contains("request(s)"), "the declined request is not its to claim: {line}");
        assert_eq!(step(&p, &st, &cwd(), T + MIN).0, Voice::Silent, "once");
        // The other member that did not decline it is still offered the request.
        let line = wake(&step(&p, &as_session(Some(ME)), &cwd(), T).0).map(str::to_string).unwrap();
        assert!(line.contains("1 request(s) on \"Deck\" are for this session"), "{line}");
        assert!(line.contains("1 edit(s) are waiting"), "{line}");
    }

    #[test]
    fn a_request_that_does_not_say_who_declined_it_is_read_as_today() {
        for declined in [None, Some("[]"), Some("null"), Some(r#""x""#)] {
            let line = wake(&step(&declined_doc(declined), &as_session(Some(MAKER)), &cwd(), T).0).map(str::to_string);
            assert!(line.as_deref().is_some_and(|l| l.contains("1 request(s)") && l.contains("1 edit(s) are waiting")), "{declined:?}: {line:?}");
        }
    }

    #[test]
    fn a_hold_the_server_could_not_read_wakes_nobody_and_a_hold_without_counts_is_read_as_before() {
        // unknown: the server says the work is held for every caller until its next read.
        let unread = sessions(r#"[{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":7,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"requests":[{"seq":7,"kind":"fit_slide","offered_to":null,"offered_until":null}],"hold":{"state":"unknown","may_take":false,"until":null,"ended":null,"waits_for_person":false,"words":"x"}}]"#);
        for name in [Some(ME), Some(MAKER), None] {
            assert_eq!(step(&unread, &as_session(name), &cwd(), T).0, Voice::Silent, "{name:?}");
        }
        // A server that sends a hold but no per-session counts: read as it was before them.
        let uncounted = sessions(r#"[{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":7,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"requests":[{"seq":7,"kind":"fit_slide","offered_to":null,"offered_until":null}],"hold":{"state":"held","may_take":false,"n_takeable":0}}]"#);
        let me = Me { name: Some(ME.into()), now: T };
        let bare = sessions(r#"[{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":7,"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"requests":[{"seq":7,"kind":"fit_slide","offered_to":null,"offered_until":null}]}]"#);
        assert_eq!(super::work_of(&uncounted.sessions, &me), super::work_of(&bare.sessions, &me));
        // A count that is not a number counts as nothing for that session.
        let odd = held_doc("held", &format!(r#"{{"{ME}":"2"}}"#), 0);
        assert_eq!(step(&odd, &as_session(Some(ME)), &cwd(), T).0, Voice::Silent);
    }

    // ── idle backoff ──
    #[test]
    fn someone_working_is_answered_at_full_rate() {
        assert_eq!(poll_every_beats(0.0, false), 1);
        assert_eq!(poll_every_beats(4.0 * MIN, false), 1);
        for b in 0..16 {
            assert!(should_poll(b, BEAT_MS, false), "beat {b}");
        }
    }

    #[test]
    fn the_ladder_rungs() {
        assert_eq!(poll_every_beats(5.0 * MIN, false), 4);
        assert_eq!(poll_every_beats(29.0 * MIN, false), 4);
        for m in [30.0, 90.0, 600.0] {
            assert_eq!(poll_every_beats(m * MIN, false), 20);
        }
    }

    #[test]
    fn the_ladder_only_ever_slows_down() {
        let mut last = 1;
        for m in 0..=120 {
            let e = poll_every_beats(m as f64 * MIN, false);
            assert!(e >= last, "rate increased again at {m}m");
            last = e;
        }
    }

    #[test]
    fn an_idle_hour_costs_a_fraction_of_what_it_did() {
        let per_hour = 3_600_000 / BEAT_MS;
        assert_eq!(per_hour, 240);
        assert_eq!((0..per_hour).filter(|b| should_poll(*b, BEAT_MS, false)).count(), 51);
        assert_eq!((per_hour..per_hour * 2).filter(|b| should_poll(*b, BEAT_MS, false)).count(), 12);
    }

    #[test]
    fn the_beat_never_slows() {
        assert!(BEAT_MS as f64 * 3.0 <= marker::STALE_MS);
        let slowest = poll_every_beats(60.0 * MIN, false) * BEAT_MS;
        assert_eq!(slowest, 300_000);
        assert!(slowest as f64 > marker::STALE_MS);
    }

    // ── presence ──
    #[test]
    fn a_long_quiet_canvas_with_someone_present_polls_once_a_minute() {
        assert_eq!(poll_every_beats(45.0 * MIN, false), 20);
        assert_eq!(poll_every_beats(45.0 * MIN, true), 4);
    }

    #[test]
    fn presence_never_speeds_the_ladder_past_what_quiet_earned() {
        assert_eq!(poll_every_beats(0.0, true), 1);
        assert_eq!(poll_every_beats(4.0 * MIN, true), 1);
        assert_eq!(poll_every_beats(10.0 * MIN, true), 4);
        assert_eq!(poll_every_beats(10.0 * MIN, false), 4);
    }

    #[test]
    fn idle_hour_costs_with_and_without_someone_present() {
        let count = |active| (240u64..480).filter(|b| b % poll_every_beats((b * 15_000) as f64, active) == 0).count();
        assert_eq!(count(false), 12);
        assert_eq!(count(true), 60);
    }

    // ── the watcher's voice ──
    fn wake(v: &Voice) -> Option<&str> {
        match v {
            Voice::Wake(t) => Some(t),
            _ => None,
        }
    }

    #[test]
    fn new_work_wakes_the_same_work_does_not() {
        let one = sessions(r#"[{"session_id":"a","n_artefact":2,"title":"Deck"}]"#);
        let (voice, st) = step(&one, &State::default(), &cwd(), 0.0);
        assert!(wake(&voice).is_some());
        assert_eq!(step(&one, &st, &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn a_second_edit_on_the_same_canvas_is_new_work() {
        let (_, st) = step(&sessions(r#"[{"session_id":"a","n_artefact":1,"title":"Deck"}]"#), &State::default(), &cwd(), 0.0);
        assert!(wake(&step(&sessions(r#"[{"session_id":"a","n_artefact":2,"title":"Deck"}]"#), &st, &cwd(), 0.0).0).is_some());
    }

    #[test]
    fn work_that_clears_then_returns_wakes_again() {
        let one = sessions(r#"[{"session_id":"a","n_artefact":1,"title":"Deck"}]"#);
        let (_, st) = step(&one, &State::default(), &cwd(), 0.0);
        let (_, st) = step(&sessions("[]"), &st, &cwd(), 0.0);
        assert!(wake(&step(&one, &st, &cwd(), 0.0).0).is_some());
    }

    #[test]
    fn items_only_the_user_can_act_on_never_wake_the_agent() {
        let p = sessions(r#"[{"session_id":"a","n_needs_human":3,"brand_slug":"acme"}]"#);
        assert_eq!(step(&p, &State::default(), &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn edits_already_in_an_agents_hands_never_wake() {
        // The phantom: an expired canvas whose five edits an agent took and
        // never finished. The inbox lists them; nobody can take them; the
        // server's own wait does not wake on them, and neither does this.
        let p = sessions(r#"[{"session_id":"old","recoverable":true,"n_artefact":5,"n_undelivered":0,"title":"Old badge"}]"#);
        assert_eq!(step(&p, &State::default(), &cwd(), 0.0).0, Voice::Silent);
        let page = sessions(r#"[{"session_id":"p","n_page":2,"n_undelivered":0}]"#);
        assert_eq!(step(&page, &State::default(), &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn an_expired_canvas_with_untaken_edits_wakes_as_the_server_wait_does() {
        let p = sessions(r#"[{"session_id":"old","recoverable":true,"n_artefact":2,"n_undelivered":2,"title":"Old badge"}]"#);
        let line = step(&p, &State::default(), &cwd(), 0.0).0;
        let line = wake(&line).unwrap();
        assert!(line.contains("revive in place"), "{line}");
    }

    #[test]
    fn the_agents_own_progress_never_wakes_it() {
        let rows = |n: u32| sessions(&format!(r#"[{{"session_id":"a","n_artefact":{n},"n_undelivered":{n},"title":"Deck"}}]"#));
        let (first, mut st) = step(&rows(3), &State::default(), &cwd(), 0.0);
        assert!(wake(&first).is_some());
        for n in [2, 1, 0] {
            let (v, next) = step(&rows(n), &st, &cwd(), 0.0);
            assert_eq!(v, Voice::Silent, "applying down to {n} is not news");
            st = next;
        }
        assert!(wake(&step(&rows(1), &st, &cwd(), 0.0).0).is_some(), "a new edit after that is");
    }

    #[test]
    fn a_new_edit_after_the_agent_applied_is_news_at_the_same_count() {
        // The agent was told about one edit and applied it while no watcher
        // ran, so nothing saw the count fall. The next edit brings it back to
        // one: only the edit number says it is new.
        let told = sessions(r#"[{"session_id":"a","n_artefact":1,"n_undelivered":1,"latest_seq":4}]"#);
        let st = State { seen: work_of(&told.sessions), ..Default::default() };
        let next = sessions(r#"[{"session_id":"a","n_artefact":1,"n_undelivered":1,"latest_seq":5}]"#);
        assert!(wake(&step(&next, &st, &cwd(), 0.0).0).is_some());
        // The same edit, still waiting, is not.
        assert_eq!(step(&told, &st, &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn applying_does_not_advance_the_edit_number() {
        let rows = |n: u32| sessions(&format!(r#"[{{"session_id":"a","n_artefact":{n},"n_undelivered":{n},"latest_seq":7}}]"#));
        let (_, mut st) = step(&rows(2), &State::default(), &cwd(), 0.0);
        for n in [1, 0] {
            let (v, next) = step(&rows(n), &st, &cwd(), 0.0);
            assert_eq!(v, Voice::Silent);
            st = next;
        }
    }

    #[test]
    fn claiming_an_edit_is_not_news_either() {
        let (_, st) = step(&sessions(r#"[{"session_id":"a","n_artefact":1,"n_undelivered":1}]"#), &State::default(), &cwd(), 0.0);
        let claimed = sessions(r#"[{"session_id":"a","n_artefact":1,"n_undelivered":0}]"#);
        assert_eq!(step(&claimed, &st, &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn a_note_in_hand_does_not_wake_again_and_a_new_note_does() {
        let notes = |n: u32| sessions(&format!(r#"[{{"session_id":"a","n_annotation":{n}}}]"#));
        let (v, st) = step(&notes(1), &State::default(), &cwd(), 0.0);
        assert!(wake(&v).is_some());
        // Reading a note does not take it: the same count is not news.
        assert_eq!(step(&notes(1), &st, &cwd(), 0.0).0, Voice::Silent);
        assert!(wake(&step(&notes(2), &st, &cwd(), 0.0).0).is_some());
    }

    #[test]
    fn the_line_carries_only_the_canvases_with_news() {
        let (_, st) = step(&sessions(r#"[{"session_id":"a","n_artefact":1,"title":"Deck"}]"#), &State::default(), &cwd(), 0.0);
        let both = sessions(r#"[{"session_id":"a","n_artefact":1,"title":"Deck"},{"session_id":"b","n_artefact":1,"title":"Poster"}]"#);
        let v = step(&both, &st, &cwd(), 0.0).0;
        let line = wake(&v).unwrap();
        assert!(line.contains("\"Poster\""), "{line}");
        assert!(!line.contains("\"Deck\""), "told before, so not told again: {line}");
    }

    #[test]
    fn the_watchers_line_never_asks_for_a_wait() {
        // The watcher IS the wait. A line that asked for one more turned every
        // edit into a loop of whole-conversation re-reads.
        let v = step(&sessions(r#"[{"session_id":"a","n_artefact":1,"n_annotation":1,"recoverable":true}]"#), &State::default(), &cwd(), 0.0).0;
        let line = wake(&v).unwrap();
        for w in ["less_stream", "wait_seconds", "loop"] {
            assert!(!line.contains(w), "{w}: {line}");
        }
    }

    #[test]
    fn a_row_from_an_older_server_counts_every_edit_as_untaken() {
        assert_eq!(work_of(&sessions(r#"[{"session_id":"a","n_page":1,"n_artefact":2}]"#).sessions), vec![("a".into(), Work { untaken: 3.0, notes: 0.0, seq: None })]);
        assert_eq!(work_of(&sessions(r#"[{"session_id":"a","n_page":1,"n_artefact":2,"n_undelivered":null}]"#).sessions)[0].1.untaken, 3.0);
        assert_eq!(work_of(&sessions(r#"[{"session_id":"a","n_artefact":2,"n_undelivered":1}]"#).sessions)[0].1.untaken, 1.0);
    }

    #[test]
    fn what_was_seen_survives_its_disk_shape() {
        let w = work_of(&sessions(r#"[{"session_id":"b","n_page":"2"},{"session_id":"a","n_annotation":1}]"#).sessions);
        assert_eq!(seen_from_json(Some(&js::parse(&js::stringify(&seen_json(&w))).unwrap())), w);
        assert_eq!(seen_from_json(None), vec![]);
        assert_eq!(seen_from_json(Some(&J::Str("junk".into()))), vec![]);
        assert_eq!(seen_from_json(Some(&js::parse(r#"[["a",1],"x",["b",1,0]]"#).unwrap())), vec![("b".into(), Work { untaken: 1.0, notes: 0.0, seq: None })]);
        let with_seq = work_of(&sessions(r#"[{"session_id":"c","n_artefact":1,"latest_seq":9}]"#).sessions);
        assert_eq!(with_seq[0].1.seq, Some(9.0));
        assert_eq!(seen_from_json(Some(&js::parse(&js::stringify(&seen_json(&with_seq))).unwrap())), with_seq);
    }

    #[test]
    fn work_already_told_does_not_wake_a_new_watcher() {
        let p = sessions(r#"[{"session_id":"a","n_artefact":1,"title":"Deck"}]"#);
        let told = State { seen: work_of(&p.sessions), ..Default::default() };
        assert_eq!(step(&p, &told, &cwd(), 0.0).0, Voice::Silent);
    }

    // ── a desktop that cannot answer ──
    #[test]
    fn a_blind_watcher_logs_once_and_never_wakes() {
        let (voice, st) = step(&blind("timeout after 700ms"), &State::default(), &cwd(), 0.0);
        let Voice::Log(line) = voice else { panic!("{voice:?}") };
        assert!(line.contains(MISSED_HINT));
        assert!(line.contains("still watching"));
        assert!(!line.contains("less_canvas_inbox"), "a log line asks nothing of anyone");
        for w in ["closed", "shut", "quit", "not running", "unreachable"] {
            assert!(!line.to_lowercase().contains(w), "{w}");
        }
        assert_eq!(step(&blind("timeout after 700ms"), &st, &cwd(), 0.0).0, Voice::Silent);
    }

    #[test]
    fn blindness_keeps_what_was_seen() {
        let p = sessions(r#"[{"session_id":"a","n_artefact":1}]"#);
        let (_, st) = step(&p, &State::default(), &cwd(), 0.0);
        let (_, st) = step(&blind("x"), &st, &cwd(), 0.0);
        assert_eq!(st.seen, work_of(&p.sessions));
        assert_eq!(step(&p, &st, &cwd(), 0.0).0, Voice::Silent, "sight returning is not news");
    }

    #[test]
    fn the_blind_line_stays_a_signal_not_a_lesson() {
        const CEILING: usize = 190;
        for r in ["timeout after 700ms", "desktop replied no_session_stale", "socket connect failed"] {
            let Voice::Log(line) = step(&blind(r), &State::default(), &cwd(), 0.0).0 else { panic!() };
            assert!(line.len() <= CEILING, "{} > {CEILING} with {r}", line.len());
        }
        assert!(MISSED_HINT.len() <= 60);
        assert!(!MISSED_HINT.contains('\u{2014}'));
    }

    #[test]
    fn an_accelerator_that_flaps_is_logged_once() {
        let (b, g) = (blind("timeout after 700ms"), sessions("[]"));
        let mut st = State::default();
        let mut spoke = 0;
        for p in [&b, &g, &b, &g, &b, &g, &b] {
            let (v, next) = step(p, &st, &cwd(), 0.0);
            assert!(wake(&v).is_none());
            spoke += (v != Voice::Silent) as u32;
            st = next;
        }
        assert_eq!(spoke, 1);
    }

    #[test]
    fn sight_returning_steadily_makes_a_relapse_news() {
        let (b, g) = (blind("timeout after 700ms"), sessions("[]"));
        let mut st = step(&b, &State::default(), &cwd(), 0.0).1;
        for _ in 0..3 {
            st = step(&g, &st, &cwd(), 0.0).1;
        }
        assert!(matches!(step(&b, &st, &cwd(), 0.0).0, Voice::Log(_)));
    }

    #[test]
    fn a_changed_reason_is_the_same_blindness() {
        let reasons = ["timeout after 700ms", "desktop replied no_session_stale"];
        let mut st = State::default();
        let mut spoke = 0;
        for i in 0..12 {
            let (v, next) = step(&blind(reasons[i % 2]), &st, &cwd(), 0.0);
            spoke += (v != Voice::Silent) as u32;
            st = next;
        }
        assert_eq!(spoke, 1);
    }

    #[test]
    fn the_watcher_waits_for_the_desktop_and_the_hooks_do_not() {
        // The hooks' 700 ms is theirs. The bounds on the watcher's own budget
        // are checked where it is declared, at compile time.
        let src = include_str!("watch.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..src.find("#[cfg(test)]").unwrap()];
        assert!(body.contains("probe_inbox_within(WATCH_BUDGET_MS)"));
        assert!(!body.contains("probe::probe_inbox()"), "the hooks' budget is not the watcher's");
    }

    #[test]
    fn a_watcher_whose_starter_is_gone_leaves() {
        assert!(!left_behind(4242, 4242));
        assert!(left_behind(4242, 1), "reparented: the session that wanted it has ended");
        assert!(!left_behind(1, 1), "started orphaned, so there is nothing to notice");
    }

    #[test]
    fn a_host_that_names_itself_is_watched_and_one_that_does_not_never_ends_the_watch() {
        assert_eq!(host_pid(Some("4242")), Some(4242));
        assert_eq!(host_pid(Some(" 4242\n")), Some(4242));
        for absent in [None, Some(""), Some("abc"), Some("1"), Some("0"), Some("-5")] {
            assert_eq!(host_pid(absent), None, "{absent:?}");
        }
        assert!(!host_gone(None), "no host named (Codex, other hosts): keep watching");
        assert!(!host_gone(Some(std::process::id() as i32)), "a live host");
        // A process that has certainly ended: start one, wait for it.
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id() as i32;
        child.wait().unwrap();
        assert!(host_gone(Some(dead)), "a host that has exited");
    }

    #[test]
    fn the_host_check_comes_before_the_look_and_says_nothing() {
        let src = include_str!("watch.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..];
        let check = body.find("if host_gone(host)").unwrap();
        assert!(check < body.find("probe_inbox_within(").unwrap(), "a gone host costs no desktop read");
        let leave = &body[check..check + body[check..].find('}').unwrap()];
        assert!(leave.contains("return stop()") && !leave.contains("say("), "{leave}");
    }

    // ── the one-shot ──
    #[test]
    fn the_command_line_takes_once_anywhere() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_args(&a(&["--once", "s1"])), (Some("s1"), true));
        assert_eq!(parse_args(&a(&["s1", "--once"])), (Some("s1"), true));
        assert_eq!(parse_args(&a(&["s1"])), (Some("s1"), false));
        assert_eq!(parse_args(&a(&["--once"])), (None, true));
        assert_eq!(parse_args(&a(&[])), (None, false));
    }

    #[test]
    fn the_one_shot_says_how_to_keep_watching() {
        let line = once_line("Designless canvas: 1 edit(s) are waiting.", "/bin/sh '/p/bin/designless' inbox-watch", "s1");
        assert!(line.starts_with("Designless canvas: 1 edit(s) are waiting. Once they are applied"));
        assert!(line.ends_with("/bin/sh '/p/bin/designless' inbox-watch --once s1"));
        assert!(line.contains("\"Designless Agent\""));
        assert!(!line.contains('\u{2014}'));
    }

    #[test]
    fn the_one_shot_never_stands_down_and_never_logs_to_stdout() {
        // Wiring guard, read from this file's own loop: a one-shot's exit is a
        // wake, so only news may end it; and a log line never reaches stdout.
        let src = include_str!("watch.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..src.find("#[cfg(test)]").unwrap()];
        assert!(body.contains("if !once && should_stand_down(&state"));
        let at = body.find("Voice::Log(line) =>").unwrap();
        let arm = &body[at..at + 120];
        assert!(arm.contains("log(&line)") && !arm.contains("say("), "{arm}");
    }

    #[test]
    fn a_desktop_gone_for_half_an_hour_ends_the_watch() {
        let t0 = 1_000_000.0;
        let st = step(&blind("timeout after 700ms"), &State::default(), &cwd(), t0).1;
        assert!(!should_stand_down(&st, t0, STAND_DOWN_MS));
        assert!(!should_stand_down(&st, t0 + 29.0 * MIN, STAND_DOWN_MS));
        assert!(should_stand_down(&st, t0 + 30.0 * MIN, STAND_DOWN_MS));
    }

    #[test]
    fn the_stand_down_clock_is_not_reset_by_failing() {
        let t0 = 1_000_000.0;
        let mut st = step(&blind("x"), &State::default(), &cwd(), t0).1;
        for i in 1..=20 {
            st = step(&blind("x"), &st, &cwd(), t0 + i as f64 * MIN).1;
        }
        assert_eq!(st.blind_since, Some(t0));
        assert!(should_stand_down(&st, t0 + 30.0 * MIN, STAND_DOWN_MS));
    }

    #[test]
    fn a_recovered_desktop_clears_the_clock() {
        let t0 = 1_000_000.0;
        let mut st = step(&blind("x"), &State::default(), &cwd(), t0).1;
        for i in 1..=3 {
            st = step(&sessions("[]"), &st, &cwd(), t0 + i as f64 * 1000.0).1;
        }
        assert_eq!(st.blind_since, None);
        assert!(!should_stand_down(&st, t0 + 60.0 * MIN, STAND_DOWN_MS));
    }

    #[test]
    fn a_watcher_that_can_see_keeps_watching() {
        let now = js::now_ms();
        assert!(!should_stand_down(&State { seen: vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: None })], healthy: 9, ..Default::default() }, now, STAND_DOWN_MS));
        assert!(!should_stand_down(&State::default(), now, STAND_DOWN_MS));
        assert!(!should_stand_down(&State { blind: false, blind_since: Some(now - 60.0 * MIN), ..Default::default() }, now, STAND_DOWN_MS));
    }

    #[test]
    fn the_stand_down_is_silent() {
        // Wiring guard: between deciding to stand down and stopping, nothing is
        // printed. Read from this file's own loop, as the original guard read its.
        let src = include_str!("watch.rs");
        let body = &src[src.find("pub async fn run(").unwrap()..src.find("#[cfg(test)]").unwrap()];
        let at = body.find("should_stand_down(&state").unwrap();
        let after = &body[at..at + 200];
        let stop_at = after.find("return stop()").unwrap();
        assert!(!after[..stop_at].contains("say("));
        assert!(!body.to_lowercase().contains("standing down"));
    }

    #[test]
    fn work_of_ignores_canvases_with_nothing_for_an_agent() {
        assert_eq!(work_of(&sessions(r#"[{"session_id":"a","n_needs_human":5}]"#).sessions), vec![]);
        assert_eq!(work_of(&[]), vec![]);
        assert_eq!(
            work_of(&sessions(r#"[{"session_id":"b","n_page":"2"},{"n_artefact":1}]"#).sessions),
            vec![("".into(), Work { untaken: 1.0, notes: 0.0, seq: None }), ("b".into(), Work { untaken: 2.0, notes: 0.0, seq: None })]
        );
    }

    // ── the server's list of what each line tells its reader to take ──
    // The server serves, beside each line, the request numbers the line tells
    // its reader to take, and how many seconds that answer stays right. Every
    // time below is either the server's (in the copy) or this Mac's (now, and
    // when the copy arrived), and the Mac's may be off by days.
    const DAY: f64 = 24.0 * 60.0 * MIN;
    const TAKE_OTHERS: &str = "1 request(s) on \"Deck\" are open to any agent session, this one included: take them now with less_canvas_ops action 'claim'.";
    const TAKE_MINE: &str = "1 request(s) on \"Deck\" are for this session: take them now with less_canvas_ops action 'claim'.";
    const LEAVE: &str = "1 request(s) on \"Deck\" are with another conversation for up to a minute, so leave them for now.";

    /// A served line pair and its list, as the server builds them.
    fn request_line(mine: Option<(&str, &str)>, others: Option<&str>, others_take: &str, valid: &str) -> String {
        let q = |v: &str| js::stringify(&J::Str(v.into()));
        let (for_line, for_take) = match mine {
            Some((line, list)) => (format!("{{{}:{}}}", q(ME), q(line)), format!("{{{}:{list}}}", q(ME))),
            None => ("{}".into(), "{}".into()),
        };
        format!(
            r#"{{"for":{for_line},"others":{},"take":{{"for":{for_take},"others":{others_take},"valid_for_s":{valid}}}}}"#,
            others.map(q).unwrap_or_else(|| "null".into())
        )
    }
    /// One row holding request `seq`, offered as given, with `extra` fields
    /// (a served line, a hold) as raw JSON.
    fn listed(seq: u32, to: Option<&str>, until: Option<f64>, declined: &[&str], extra: &str) -> Vec<J> {
        let q = |v: Option<String>| v.map(|v| js::stringify(&J::Str(v))).unwrap_or_else(|| "null".into());
        let declined: Vec<String> = declined.iter().map(|d| q(Some(d.to_string()))).collect();
        let extra = if extra.is_empty() { String::new() } else { format!(",{extra}") };
        sessions(&format!(
            r#"[{{"session_id":"a","title":"Deck","n_artefact":1,"n_undelivered":1,"latest_seq":{seq},"n_value_artefact":0,"n_value_undelivered":0,"latest_value_seq":null,"requests":[{{"seq":{seq},"kind":"fit_slide","offered_to":{},"offered_until":{},"declined_by":[{}]}}]{extra}}}]"#,
            q(to.map(str::to_string)),
            q(until.map(js::iso_string)),
            declined.join(",")
        ))
        .sessions
    }
    /// The desktop's copy as it reaches the bridge: read at `received_at` on
    /// this Mac's clock, `age_ms` old by the desktop's own count.
    fn copy(sessions: &[J], received_at: f64, age_ms: f64) -> Probe {
        Probe { sessions: sessions.to_vec(), age_ms, received_at: Some(received_at), ..Default::default() }
    }
    /// A once-mode watcher armed `n` times in a row, each starting from the
    /// record on disk: how many times it woke, the last wake, and the record.
    fn arms(p: &Probe, seen: &[(String, Work)], name: Option<&str>, now: f64, n: usize) -> (usize, Option<String>, Vec<(String, Work)>) {
        let (mut wakes, mut last, mut seen) = (0, None, seen.to_vec());
        for _ in 0..n {
            let st = State { seen: seen_from_json(Some(&seen_json(&seen))), name: name.map(str::to_string), ..Default::default() };
            let (v, next) = step(p, &st, &cwd(), now);
            if let Some(line) = wake(&v) {
                wakes += 1;
                last = Some(line.to_string());
            }
            seen = next.seen;
        }
        (wakes, last, seen)
    }
    /// What a hook records for a copy: the same call `note_seen` makes.
    fn hook_record(p: &Probe, before: &[(String, Work)], name: Option<&str>, now: f64) -> Vec<(String, Work)> {
        told_of(&p.sessions, &Me { name: name.map(str::to_string), now }, p.age_at(now), before).1
    }
    fn told(seq: f64) -> Vec<(String, Work)> {
        vec![("a".into(), Work { untaken: 1.0, notes: 0.0, seq: Some(seq) })]
    }

    #[test]
    fn told_to_take_by_its_own_line_is_recorded_and_wakes_once() {
        let rows = listed(8, Some(ME), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(Some((TAKE_MINE, "[8]")), None, "[]", "60")));
        let p = copy(&rows, T, 0.0);
        let (wakes, line, seen) = arms(&p, &[], Some(ME), T, 3);
        assert_eq!(wakes, 1);
        assert!(line.unwrap().contains(TAKE_MINE));
        assert_eq!(js::stringify(&seen_json(&seen)), r#"[["a",1,0,8]]"#);
    }

    #[test]
    fn told_to_take_by_the_line_for_every_session_is_recorded_and_wakes_once() {
        let rows = listed(7, None, None, &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[7]", "null")));
        for name in [Some(ME), None] {
            let (wakes, line, seen) = arms(&copy(&rows, T, 0.0), &[], name, T, 3);
            assert_eq!((wakes, seen), (1, told(7.0)), "{name:?}");
            assert!(line.unwrap().contains(TAKE_OTHERS));
        }
    }

    #[test]
    fn a_row_with_only_open_requests_never_goes_stale_by_age() {
        // valid_for_s null: nothing on the row is held, so the list stands
        // however old the copy is.
        let rows = listed(7, None, None, &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[7]", "null")));
        let p = copy(&rows, T, DAY);
        let (wakes, line, seen) = arms(&p, &[], Some(ME), T + DAY, 3);
        assert_eq!((wakes, seen), (1, told(7.0)));
        assert!(line.unwrap().contains(TAKE_OTHERS));
    }

    #[test]
    fn told_to_leave_on_a_fresh_copy_records_nothing_and_wakes_nobody_whatever_the_mac_clock_says() {
        let rows = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "60")));
        // The Mac's clock reads the window as passed (ahead by days), as
        // running (right), and as far off (behind): the list decides.
        for skew in [11.0 * DAY, 0.0, -11.0 * DAY] {
            let now = T + skew + 10_000.0;
            let p = copy(&rows, T + skew, 0.0);
            assert_eq!(hook_record(&p, &[], Some(ME), now), vec![], "{skew}");
            assert_eq!(arms(&p, &[], Some(ME), now, 3), (0, None, vec![]), "{skew}");
        }
    }

    #[test]
    fn told_to_leave_on_a_stale_copy_says_no_take_records_nothing_and_wakes_nobody() {
        let rows = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "60")));
        // The copy arrived 70 s ago on a clock that reads right: the window
        // has passed by every clock, and the list is past its 60 s.
        let p = copy(&rows, T, 0.0);
        let now = T + 70_000.0;
        assert_eq!(hook_record(&p, &[], Some(ME), now), vec![]);
        assert_eq!(arms(&p, &[], Some(ME), now, 3), (0, None, vec![]));
        let text = probe::summarize_inbox(&p.sessions, "/tmp", probe::Opts { me: Me { name: Some(ME.into()), now }, copy_age_ms: p.age_at(now), ..probe::Opts::default() });
        assert!(!text.contains("request(s)"), "neither the stale line nor the bridge's own: {text}");
        // What was told before a stale copy stays told.
        assert_eq!(hook_record(&p, &told(8.0), Some(ME), now), told(8.0));
    }

    #[test]
    fn a_declined_request_is_never_told_even_when_a_list_names_it() {
        let rows = listed(7, None, None, &[ME], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[7]", "null")));
        let p = copy(&rows, T, 0.0);
        assert_eq!(hook_record(&p, &[], Some(ME), T), vec![]);
        assert_eq!(arms(&p, &[], Some(ME), T, 3).0, 0);
        // Another session that did not decline it is told.
        assert_eq!(arms(&p, &[], Some(OTHER), T, 3).2, told(7.0));
    }

    #[test]
    fn a_window_passing_while_idle_wakes_once_on_the_next_fresh_copy() {
        let leave = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "60")));
        let take = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[8]", "null")));
        let first = copy(&leave, T, 0.0);
        let mut seen = hook_record(&first, &[], Some(ME), T);
        let mut wakes = Vec::new();
        // The desktop keeps the same copy while the window passes, then reads
        // the server again.
        for (p, now) in [(&first, T + 30_000.0), (&first, T + 70_000.0), (&first, T + 100_000.0)] {
            let (n, _, next) = arms(p, &seen, Some(ME), now, 1);
            assert_eq!(n, 0, "no wake on the copy that says leave, fresh or stale, at {now}");
            assert_eq!(next, vec![], "nothing told yet");
            seen = next;
        }
        let fresh = copy(&take, T + 101_000.0, 0.0);
        for _ in 0..3 {
            let (n, line, next) = arms(&fresh, &seen, Some(ME), T + 101_000.0, 1);
            if n > 0 {
                wakes.push(line.unwrap());
            }
            seen = next;
        }
        assert_eq!(wakes.len(), 1, "{wakes:?}");
        assert!(wakes[0].contains(TAKE_OTHERS), "{}", wakes[0]);
        assert_eq!(seen, told(8.0));
    }

    #[test]
    fn a_hold_ending_within_the_same_second_wakes_once_on_the_next_fresh_copy() {
        // The server read its clock 0.2 s before the hold ended: it rounds up
        // to one second, and the next copy, read after the end, lists it.
        let leave = listed(8, Some(OTHER), Some(T + 200.0), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "1")));
        let take = listed(8, Some(OTHER), Some(T + 200.0), &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[8]", "null")));
        let first = copy(&leave, T, 0.0);
        let seen = hook_record(&first, &[], Some(ME), T);
        let (n, _, seen) = arms(&first, &seen, Some(ME), T + 1_500.0, 3);
        assert_eq!((n, seen.clone()), (0, vec![]));
        let (n, line, seen) = arms(&copy(&take, T + 1_600.0, 0.0), &seen, Some(ME), T + 1_600.0, 3);
        assert_eq!((n, seen), (1, told(8.0)));
        assert!(line.unwrap().contains(TAKE_OTHERS));
    }

    #[test]
    fn a_list_that_is_absent_malformed_or_not_above_zero_seconds_is_counted_as_before() {
        // Each of these is read as a server with no list: main's counting,
        // never stale on arrival. The request is open, so it is told.
        let open = |line: &str| listed(7, None, None, &[], &format!(r#""request_line":{line}"#));
        let q = |v: &str| js::stringify(&J::Str(v.into()));
        let no_take = format!(r#"{{"for":{{}},"others":{}}}"#, q(TAKE_OTHERS));
        for line in [
            no_take,
            request_line(None, Some(TAKE_OTHERS), "[]", "0"),
            request_line(None, Some(TAKE_OTHERS), "[]", "-5"),
            request_line(None, Some(TAKE_OTHERS), "[]", r#""60""#),
            request_line(None, Some(TAKE_OTHERS), "[]", "true"),
            request_line(None, Some(TAKE_OTHERS), r#"["7"]"#, "60"),
            request_line(None, Some(TAKE_OTHERS), "null", "60"),
            format!(r#"{{"for":{{}},"others":{},"take":{{"for":{{}},"others":[]}}}}"#, q(TAKE_OTHERS)),
            format!(r#"{{"for":{{}},"others":{},"take":[7]}}"#, q(TAKE_OTHERS)),
        ] {
            let rows = open(&line);
            let p = copy(&rows, T, DAY);
            assert_eq!(probe::served_take(&rows[0], &Me { name: Some(ME.into()), now: T + DAY }, DAY), probe::Take::Counted, "{line}");
            let (wakes, _, seen) = arms(&p, &[], Some(ME), T + DAY, 3);
            assert_eq!((wakes, seen), (1, told(7.0)), "{line}");
        }
        // An older server, without the list and without the line: the bridge's own sentence.
        let (wakes, last, seen) = arms(&copy(&listed(7, None, None, &[], ""), T, 0.0), &[], Some(ME), T, 3);
        assert_eq!((wakes, seen), (1, told(7.0)));
        assert!(last.unwrap().contains(CLAIM_LINE));
    }

    #[test]
    fn with_no_served_line_a_list_changes_nothing_in_the_watcher() {
        // A list the server sends beside no line this session is printed.
        let q = |v: &str| js::stringify(&J::Str(v.into()));
        let lines = [
            r#"{"for":{},"others":null,"take":{"for":{},"others":[],"valid_for_s":60}}"#.to_string(),
            format!(r#"{{"for":{{}},"others":{},"take":{{"for":{{}},"others":[],"valid_for_s":60}}}}"#, q("two\nlines")),
        ];
        for (to, until) in [(None, None), (Some(OTHER), Some(T + MIN)), (Some(ME), Some(T + MIN))] {
            let bare = copy(&listed(8, to, until, &[], ""), T, 0.0);
            for line in &lines {
                let served = copy(&listed(8, to, until, &[], &format!(r#""request_line":{line}"#)), T, 0.0);
                for now in [T, T + 70_000.0] {
                    for name in [Some(ME), None] {
                        let st = as_session(name);
                        assert_eq!(step(&served, &st, &cwd(), now), step(&bare, &st, &cwd(), now), "{to:?} {line} {now} {name:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_wake_loop_four_rows_three_arms_then_the_hold_ends() {
        let take_line = listed(7, None, None, &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[7]", "null")));
        let leave = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "60")));
        let after = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[8]", "null")));
        let job = listed(
            8,
            None,
            None,
            &[],
            &format!(r#""hold":{{"state":"held","may_take":false,"n_takeable_for":{{"{MAKER}":1}},"n_takeable_others":0}},"request_line":{{"for":{{}},"others":null,"take":{{"for":{{}},"others":[],"valid_for_s":60}}}}"#),
        );
        let job_after = listed(8, None, None, &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[8]", "null")));
        // (the copy and when it is read, the copy after the hold ends)
        let rows: [(&str, Probe, f64, Probe); 4] = [
            ("take line", copy(&take_line, T, 0.0), T, copy(&listed(9, None, None, &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[9]", "null"))), T + 2.0 * MIN, 0.0)),
            ("fresh leave line", copy(&leave, T, 0.0), T + 10_000.0, copy(&after, T + 2.0 * MIN, 0.0)),
            ("stale leave line", copy(&leave, T, 0.0), T + 70_000.0, copy(&after, T + 2.0 * MIN, 0.0)),
            ("job-held row", copy(&job, T, 0.0), T + 10_000.0, copy(&job_after, T + 2.0 * MIN, 0.0)),
        ];
        for (what, p, now, ended) in rows {
            // The hook at the person's turn, then three arms on the same row.
            let seen = hook_record(&p, &[], Some(ME), now);
            let (wakes, _, seen) = arms(&p, &seen, Some(ME), now, 3);
            assert!(wakes <= 1, "{what}: {wakes} wakes on an unchanged row");
            let (wakes, line, seen) = arms(&ended, &seen, Some(ME), T + 2.0 * MIN, 3);
            assert_eq!(wakes, 1, "{what}: exactly one wake after the hold ends");
            assert!(line.unwrap().contains(TAKE_OTHERS), "{what}");
            assert_eq!(arms(&ended, &seen, Some(ME), T + 3.0 * MIN, 3).0, 0, "{what}: and none after it");
        }
    }

    #[test]
    fn a_mac_clock_days_off_either_way_wakes_once_through_a_hold_that_ends_while_idle() {
        let leave = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(LEAVE), "[]", "60")));
        let take = listed(8, Some(OTHER), Some(T + MIN), &[], &format!(r#""request_line":{}"#, request_line(None, Some(TAKE_OTHERS), "[8]", "null")));
        for skew in [-11.0 * DAY, 11.0 * DAY] {
            // Every Mac time below is the server's time plus the skew: when
            // the copy arrived, and now. The server's own times are unchanged.
            let mac = |t: f64| t + skew;
            let first = copy(&leave, mac(T), 0.0);
            let mut seen = hook_record(&first, &[], Some(ME), mac(T));
            assert_eq!(seen, vec![], "{skew}: nothing told at the turn");
            let mut wakes = 0;
            for t in [T + 15_000.0, T + 45_000.0, T + 75_000.0, T + 105_000.0] {
                let (n, _, next) = arms(&first, &seen, Some(ME), mac(t), 1);
                wakes += n;
                assert_eq!(next, vec![], "{skew}: nothing told before the served answer says so, at {t}");
                seen = next;
            }
            assert_eq!(wakes, 0, "{skew}");
            // The desktop's next copy, read after the hold ended, 30 s old by its own count.
            let fresh = copy(&take, mac(T + 120_000.0), 30_000.0);
            let (n, line, seen) = arms(&fresh, &seen, Some(ME), mac(T + 120_000.0), 3);
            assert_eq!((n, seen), (1, told(8.0)), "{skew}");
            assert!(line.unwrap().contains(TAKE_OTHERS), "{skew}");
        }
    }

    #[test]
    fn the_copys_age_is_measured_on_one_clock() {
        let p = Probe { age_ms: 4_000.0, received_at: Some(T), ..Default::default() };
        assert_eq!(p.age_at(T + 6_000.0), 10_000.0);
        // The same span on a clock 11 days off either way.
        for skew in [-11.0 * DAY, 11.0 * DAY] {
            let q = Probe { received_at: Some(T + skew), ..p.clone() };
            assert_eq!(q.age_at(T + skew + 6_000.0), 10_000.0, "{skew}");
        }
        // A clock set back after the copy arrived never makes it younger than the desktop said.
        assert_eq!(p.age_at(T - 60_000.0), 4_000.0);
        // The desktop's own count rides the frame; a copy it read for this answer says none.
        assert_eq!(probe::read_frame(r#"{"op":"inbox","sessions":[],"served_by":"realtime-cache","age_ms":2500}"#).age_ms, 2_500.0);
        for frame in [r#"{"op":"inbox","sessions":[],"served_by":"http"}"#, r#"{"op":"inbox","sessions":[],"age_ms":-1}"#, r#"{"op":"inbox","sessions":[],"age_ms":"9"}"#] {
            assert_eq!(probe::read_frame(frame).age_ms, 0.0, "{frame}");
        }
    }
}
