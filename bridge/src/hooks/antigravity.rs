//! Antigravity's hook contract, met by the hooks written for Claude Code's.
//!
//! Antigravity runs the plugin's root `hooks.json` with its own input and
//! reads its own output. The input is camelCase: the event is named in
//! `hookEventName` and the conversation in `conversationId`. The output is a
//! list of steps to inject, and anything else is refused as a failed hook
//! (its parser rejects Claude Code's `hookSpecificOutput`, seen 2026-12-06).
//!
//! So an Antigravity call is put into Claude Code's shape on the way in and
//! back into Antigravity's on the way out, and the hooks themselves stay one
//! set of code for every host. Recognised only when both camelCase keys are
//! there; any other input passes through untouched.
//!
//! Two event differences are handled here, not in the hooks:
//!   - `PreInvocation` runs before every model call of a turn, where Claude
//!     Code's `UserPromptSubmit` runs once. Only the turn's first call
//!     (`invocationNum` 0) is passed on, so the wake line is said once and
//!     the inbox is not read before every call.
//!   - `Stop` says whether a hook already kept the turn going
//!     (`continuationActive`) and whether background work is still running
//!     (`fullyIdle`). The first maps to `stop_hook_active`, so the drain
//!     check never loops; while work still runs the check is skipped, as it
//!     is while this session's own agent is at work in Claude Code.

use super::js::{self, J};

/// The Antigravity event this input names, or None for any other host.
pub fn event(data: &J) -> Option<&str> {
    let ev = js::nonempty_str(js::get(Some(data), "hookEventName"))?;
    js::nonempty_str(js::get(Some(data), "conversationId"))?;
    Some(ev)
}

/// Claude Code's shape of this Antigravity input, or None when the hook should
/// stay silent for this call.
pub fn to_claude_input(data: &J) -> Option<String> {
    let ev = event(data)?;
    if ev == "PreInvocation" && js::num_or_zero(js::get(Some(data), "invocationNum")) > 0.0 {
        return None;
    }
    if ev == "Stop" && matches!(js::get(Some(data), "fullyIdle"), Some(J::Bool(false))) {
        return None;
    }
    let J::Obj(pairs) = data else { return None };
    let mut out = pairs.clone();
    let sid = js::get(Some(data), "conversationId").cloned().unwrap_or(J::Null);
    js::set(&mut out, "session_id", sid);
    if let Some(p) = js::get(Some(data), "transcriptPath").cloned() {
        js::set(&mut out, "transcript_path", p);
    }
    if let Some(p) = js::get(Some(data), "lastUserInput").cloned() {
        js::set(&mut out, "prompt", p);
    }
    // A sub-agent runs in a conversation of its own under the root one: it
    // hears what waits and records nothing, as `agent_id` marks in Claude Code.
    let root = js::nonempty_str(js::get(Some(data), "rootConversationId"));
    let own = js::nonempty_str(js::get(Some(data), "conversationId"));
    if root.is_some() && root != own {
        js::set(&mut out, "agent_id", J::Str(own.unwrap_or_default().to_string()));
    }
    js::set(&mut out, "stop_hook_active", J::Bool(js::truthy(js::get(Some(data), "continuationActive"))));
    js::set(&mut out, "hook_event_name", J::Str(ev.to_string()));
    Some(js::stringify(&J::Obj(out)))
}

/// Antigravity's shape of a hook's Claude Code output for event `ev`, or None
/// when there is nothing Antigravity can take (silence, never a failed hook).
pub fn to_antigravity_output(ev: &str, out: &str) -> Option<String> {
    let parsed = js::parse(out)?;
    let context = js::nonempty_str(js::get(js::get(Some(&parsed), "hookSpecificOutput"), "additionalContext"))?;
    let step = js::obj(vec![(
        "systemMessage",
        js::obj(vec![("systemMessage", J::Str(context.to_string()))]),
    )]);
    let mut pairs = vec![("injectSteps", J::Arr(vec![step]))];
    match ev {
        "SessionStart" | "PreInvocation" => {}
        // A drain line keeps the turn going so the agent takes the edits;
        // `continuationActive` on the next Stop stops it asking again.
        "Stop" => pairs.push(("terminationBehavior", J::Str("force_continue".into()))),
        _ => return None,
    }
    Some(js::stringify(&js::obj(pairs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = r#"{"conversationId":"eb34686c-897a-4f5e-a418-6810b6bb140e","cwd":"/w","hookEventName":"SessionStart","modelName":"gemini-4-neon-low","rootConversationId":"eb34686c-897a-4f5e-a418-6810b6bb140e"}"#;

    fn input(raw: &str) -> Option<J> {
        to_claude_input(&js::parse(raw).unwrap()).and_then(|s| js::parse(&s))
    }

    #[test]
    fn only_antigravity_input_is_recognised() {
        assert_eq!(event(&js::parse(START).unwrap()), Some("SessionStart"));
        for other in [
            r#"{"session_id":"s1","cwd":"/w","hook_event_name":"SessionStart"}"#,
            r#"{"hookEventName":"SessionStart","cwd":"/w"}"#,
            r#"{"conversationId":"c1","cwd":"/w"}"#,
            r#"{"hookEventName":"","conversationId":"c1"}"#,
            "[]",
            "null",
        ] {
            assert_eq!(event(&js::parse(other).unwrap()), None, "{other}");
        }
    }

    #[test]
    fn the_conversation_becomes_the_session() {
        let v = input(START).unwrap();
        assert_eq!(js::nonempty_str(js::get(Some(&v), "session_id")), Some("eb34686c-897a-4f5e-a418-6810b6bb140e"));
        assert_eq!(js::nonempty_str(js::get(Some(&v), "cwd")), Some("/w"));
        assert!(!js::truthy(js::get(Some(&v), "stop_hook_active")));
        assert!(js::nullish(js::get(Some(&v), "agent_id")), "the root conversation is the session's own");
    }

    #[test]
    fn a_sub_agent_is_marked_as_one() {
        let sub = r#"{"conversationId":"c2","rootConversationId":"c1","cwd":"/w","hookEventName":"SessionStart"}"#;
        assert_eq!(js::nonempty_str(js::get(input(sub).as_ref(), "agent_id")), Some("c2"));
    }

    #[test]
    fn the_person_s_words_are_the_prompt() {
        let pre = r#"{"conversationId":"c1","cwd":"/w","hookEventName":"PreInvocation","invocationNum":0,"lastUserInput":"make a deck"}"#;
        assert_eq!(js::nonempty_str(js::get(input(pre).as_ref(), "prompt")), Some("make a deck"));
    }

    #[test]
    fn only_the_first_model_call_of_a_turn_wakes() {
        let first = r#"{"conversationId":"c1","cwd":"/w","hookEventName":"PreInvocation","invocationNum":0,"initialNumSteps":1}"#;
        let later = r#"{"conversationId":"c1","cwd":"/w","hookEventName":"PreInvocation","invocationNum":3,"initialNumSteps":1}"#;
        assert!(input(first).is_some());
        assert!(input(later).is_none());
    }

    #[test]
    fn stop_never_loops_and_waits_for_background_work() {
        let again = r#"{"conversationId":"c1","cwd":"/w","hookEventName":"Stop","continuationActive":true,"fullyIdle":true,"executionNum":1}"#;
        let v = input(again).unwrap();
        assert!(js::truthy(js::get(Some(&v), "stop_hook_active")));
        let busy = r#"{"conversationId":"c1","cwd":"/w","hookEventName":"Stop","continuationActive":false,"fullyIdle":false}"#;
        assert!(input(busy).is_none());
    }

    #[test]
    fn context_becomes_an_injected_system_message() {
        let out = r#"{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"line"}}"#;
        let v = js::parse(&to_antigravity_output("SessionStart", out).unwrap()).unwrap();
        let J::Arr(steps) = js::get(Some(&v), "injectSteps").unwrap() else { panic!() };
        assert_eq!(steps.len(), 1);
        assert_eq!(js::nonempty_str(js::get(js::get(steps.first(), "systemMessage"), "systemMessage")), Some("line"));
        assert!(js::nullish(js::get(Some(&v), "terminationBehavior")));
    }

    #[test]
    fn a_drain_line_keeps_the_turn_going() {
        let out = r#"{"hookSpecificOutput":{"hookEventName":"Stop","additionalContext":"drain"}}"#;
        let v = js::parse(&to_antigravity_output("Stop", out).unwrap()).unwrap();
        assert_eq!(js::nonempty_str(js::get(Some(&v), "terminationBehavior")), Some("force_continue"));
    }

    #[test]
    fn nothing_antigravity_cannot_take_is_printed() {
        assert_eq!(to_antigravity_output("SessionStart", ""), None);
        assert_eq!(to_antigravity_output("SessionStart", "not json"), None);
        assert_eq!(to_antigravity_output("SessionStart", r#"{"decision":"block","reason":"x"}"#), None);
        assert_eq!(to_antigravity_output("PostToolUse", r#"{"hookSpecificOutput":{"additionalContext":"x"}}"#), None);
    }
}
