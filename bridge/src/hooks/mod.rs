//! The plugin's hooks and its live watcher, as subcommands of this binary.
//!
//! They used to be scripts that needed Node, which no host guarantees: a
//! machine with only the host app installed failed every hook. Here they need
//! nothing beyond the binary the plugin already ships.
//!
//!   designless-mcp-bridge hook <name>               the host's event hooks
//!   designless-mcp-bridge inbox-watch [--once] <id> the watcher the agent starts
//!
//! Behaviour is the scripts' own, file for file and line for line: the same
//! stdin handling, the same text on stdout, the same files under `~` in the
//! same shapes (other copies of the plugin may be reading them), and the same
//! fail-open rule: any error is silence and exit 0.

mod events;
mod host_event;
mod js;
mod marker;
mod probe;
mod watch;

use std::io::{Read, Write};

/// The event hooks, by the names the host configuration uses.
pub const HOOKS: [&str; 6] = [
    "session-start-inbox",
    "canvas-wake",
    "canvas-drain-check",
    "canvas-arm-watch",
    // The wired name stays as it always was: some hosts keep an approval per
    // hook line, so a renamed line would sit unapproved and silent after an
    // update, and an older binary given a new name would not know it. What it
    // runs is the stamp after a compose (events.rs), which writes nothing in
    // the person's folder.
    "compose-epilogue",
    "conversation-end",
];

/// What every hook and the watcher read from the machine.
pub struct Env {
    /// `os.homedir()`
    pub home: String,
    /// The command that starts the watcher, as the arm line prints it.
    pub watcher: String,
}

impl Env {
    fn detect() -> Option<Env> {
        Some(Env { home: js::home_dir()?, watcher: watcher_command() })
    }
}

/// `/bin/sh '<plugin>/bin/designless' inbox-watch`, located from this
/// executable, which lives beside the launcher.
fn watcher_command() -> String {
    let launcher = std::env::current_exe()
        .ok()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .and_then(|p| p.parent().map(|d| d.join("designless")))
        .map(|p| p.to_string_lossy().into_owned());
    match launcher {
        // A single-quoted path is one argument whatever it contains; a quote
        // inside it is closed, escaped and reopened.
        Some(p) => format!("/bin/sh '{}' inbox-watch", p.replace('\'', "'\\''")),
        None => "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless inbox-watch".into(),
    }
}

fn read_stdin() -> String {
    let mut raw = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut raw);
    String::from_utf8_lossy(&raw).into_owned()
}

fn runtime() -> Option<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread().enable_all().build().ok()
}

/// The hook a wired name runs.
async fn dispatch(name: &str, raw: &str, env: &Env) -> Option<String> {
    match name {
        "session-start-inbox" => events::session_start(raw, env).await,
        "canvas-wake" => events::canvas_wake(raw, env).await,
        "canvas-drain-check" => events::drain_check(raw, env).await,
        "canvas-arm-watch" => events::arm_watch(raw, env).await,
        "compose-epilogue" => events::stamp_after_compose(raw, env).await,
        "conversation-end" => host_event::conversation_end(raw).await,
        _ => None,
    }
}

/// Run one hook. Always exits 0: a hook never blocks the turn, and an unknown
/// name or any failure is silence.
pub fn run_hook(name: Option<&str>) -> i32 {
    let outcome = std::panic::catch_unwind(|| {
        let name = name?;
        if !HOOKS.contains(&name) {
            return None;
        }
        let env = Env::detect()?;
        let raw = read_stdin();
        let rt = runtime()?;
        rt.block_on(dispatch(name, &raw, &env))
    });
    if let Ok(Some(out)) = outcome {
        let mut stdout = std::io::stdout().lock();
        let _ = stdout.write_all(out.as_bytes());
        let _ = stdout.flush();
    }
    0
}

/// Run the watcher until it has news (with `--once`), stands down, is
/// stopped, or finds one running. `args` are the words after `inbox-watch`.
pub fn run_watch(args: &[String]) -> i32 {
    std::panic::catch_unwind(|| {
        let env = Env::detect()?;
        let rt = runtime()?;
        Some(rt.block_on(watch::run(args, &env)))
    })
    .ok()
    .flatten()
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{dispatch, events, Env, HOOKS};

    /// Both wiring files, byte for byte as the release before this one.
    const HOOKS_JSON_BEFORE: &str = r##"{
  "hooks": {
    "SessionStart": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook session-start-inbox"
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook canvas-wake"
          }
        ]
      }
    ],
    "Stop": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook canvas-drain-check"
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": ".*less_.*",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook canvas-arm-watch"
          }
        ]
      },
      {
        "matcher": ".*less_canvas_compose$",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook compose-epilogue"
          }
        ]
      }
    ],
    "SessionEnd": [
      {
        "matcher": "",
        "hooks": [
          {
            "type": "command",
            "command": "/bin/sh \"${CLAUDE_PLUGIN_ROOT}\"/bin/designless hook conversation-end"
          }
        ]
      }
    ]
  }
}
"##;
    const CURSOR_HOOKS_JSON_BEFORE: &str = r##"{
  "version": 1,
  "hooks": {
    "sessionStart": [
      {
        "command": "/bin/sh ./bin/designless hook session-start-inbox"
      }
    ],
    "beforeSubmitPrompt": [
      {
        "command": "/bin/sh ./bin/designless hook canvas-wake"
      }
    ],
    "stop": [
      {
        "command": "/bin/sh ./bin/designless hook canvas-drain-check",
        "loop_limit": 3
      }
    ],
    "afterMCPExecution": [
      {
        "command": "/bin/sh ./bin/designless hook compose-epilogue"
      }
    ]
  }
}
"##;

    /// What was made for a workspace lives on the server, which answers it
    /// when a session starts there. The wiring is untouched, so every host
    /// runs the same hook lines it ran before; the compose hook among them
    /// now stamps the home folder and writes nothing in the person's folder
    /// (events.rs).
    #[test]
    fn the_wiring_is_unchanged_and_the_plugin_writes_no_note_in_the_persons_folder() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (wiring, before) in [("hooks/hooks.json", HOOKS_JSON_BEFORE), ("hooks/cursor.hooks.json", CURSOR_HOOKS_JSON_BEFORE)] {
            let text = std::fs::read_to_string(root.join(wiring)).unwrap();
            assert_eq!(text, before, "{wiring} changed");
            assert!(text.contains("hook compose-epilogue"), "{wiring} lost the compose hook");
        }
        for name in HOOKS {
            let wired = HOOKS_JSON_BEFORE.contains(&format!("hook {name}")) || CURSOR_HOOKS_JSON_BEFORE.contains(&format!("hook {name}"));
            assert!(wired, "{name} is run by no wiring");
        }
        // Only the reader of an earlier release's note (for the watcher ask,
        // until it ages out) may name the file, and nothing writes it.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                if name == "mod.rs" || !text.contains("compose-epilogue.json") {
                    continue;
                }
                assert_eq!(name, "events.rs", "{} names the folder note", p.display());
                let production = &text[..text.find("#[cfg(test)]").unwrap_or(text.len())];
                assert_eq!(production.matches("compose-epilogue.json").count(), 1, "one reader, nothing else");
                assert!(!production.contains("fn write_epilogue"));
            }
        }
    }

    #[test]
    fn the_compose_epilogue_name_runs_the_stamp_and_writes_nothing_in_the_folder() {
        let base = std::env::temp_dir().join(format!("bridge-wired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, work) = (base.join("home"), base.join("work"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let (home_s, work_s) = (home.to_string_lossy().into_owned(), work.to_string_lossy().into_owned());
        let env = Env { home: home_s.clone(), watcher: "w".into() };
        let raw = format!(
            r#"{{"tool_name":"mcp__plugin_designless_less-mcp__less_canvas_compose","cwd":{},"tool_response":{{"content":[{{"type":"text","text":"Composed."}}]}}}}"#,
            serde_json::Value::String(work_s.clone())
        );
        let now = super::js::now_ms();
        assert!(!events::made_here_recently(&home_s, &work_s, now));
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert_eq!(rt.block_on(dispatch("compose-epilogue", &raw, &env)), None, "prints nothing");
        assert!(events::made_here_recently(&home_s, &work_s, super::js::now_ms()), "the stamp is written");
        assert_eq!(std::fs::read_dir(&work).unwrap().count(), 0, "nothing in the person's folder");
        let _ = std::fs::remove_dir_all(&base);
    }
}
