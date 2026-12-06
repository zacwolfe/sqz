//! Cursor-shaped hook input gets the grouped rewrite, and each rewrite
//! behaves like the original command in a real shell: same exit status,
//! every line of output still there.
#![cfg(unix)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn sqz() -> &'static str {
    env!("CARGO_BIN_EXE_sqz")
}

/// Run `sqz hook claude` on `payload` for a user whose shell is `shell`,
/// with Claude Code's settings pointed at `config` (an empty directory:
/// Cursor has no allow rules to find, and the rewrite must not need any).
fn hook(payload: &str, shell: &str, config: &Path) -> std::process::Output {
    let mut child = Command::new(sqz())
        .args(["hook", "claude"])
        .env("SHELL", shell)
        .env("CLAUDE_CONFIG_DIR", config)
        .env("CLAUDE_PROJECT_DIR", config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

/// A Cursor preToolUse payload for `command` in `cwd`, with the top-level
/// `cursor_version` string Cursor sends and Claude Code never does.
fn cursor_payload(command: &str, cwd: &str) -> String {
    serde_json::json!({
        "cursor_version": "3.27.12",
        "hook_event_name": "preToolUse",
        "tool_name": "Shell",
        "tool_input": {"command": command, "cwd": cwd, "timeout": 30000},
        "conversation_id": "conv-1",
        "generation_id": "gen-1",
        "session_id": "conv-1",
        "tool_use_id": "tool-1",
        "workspace_roots": [cwd],
        "cwd": cwd
    })
    .to_string()
}

/// The shells to verify in, skipping the ones this machine lacks.
fn shells() -> Vec<&'static str> {
    ["/bin/zsh", "/bin/bash"]
        .into_iter()
        .filter(|shell| Path::new(shell).exists())
        .collect()
}

/// Compound commands of the shapes Cursor's Shell tool sends: a pipeline,
/// a `;` list, command substitution, a loop, a heredoc, a failed first
/// command under `&&`, a failing pipeline stage, merged stderr with a
/// failure status, and a recovered `||`.
const CASES: &[&str] = &[
    "printf 'a\\nb\\n' | sort -r",
    "echo one; echo two",
    "echo $(echo nested | tr a-z A-Z)",
    "for i in 1 2 3; do echo \"n$i\"; done",
    "cat <<'EOF'\nline | with ; ops &\nEOF",
    "false && echo x",
    "printf 'out\\n' | false",
    "sh -c 'echo out; echo err >&2; exit 3'",
    "true || echo recovered",
];

/// Run `command` the way an agent's shell tool does, stderr merged.
fn run(shell: &str, command: &str, dir: &Path, home: &Path) -> (i32, String) {
    let script = format!("exec 2>&1\n{command}\nst=$?\nexit $st");
    let bin_dir = Path::new(sqz()).parent().unwrap();
    let path = format!("{}:{}", bin_dir.display(), std::env::var("PATH").unwrap_or_default());
    let out = Command::new(shell)
        .arg("-c")
        .arg(&script)
        .current_dir(dir)
        .env("PATH", path)
        .env("HOME", home)
        .env("SQZ_DB_PATH", home.join("sessions.db"))
        .env("SQZ_QUIET", "1")
        .env("SQZ_NO_DEDUP", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).to_string())
}

#[test]
fn cursor_rewrites_behave_like_the_original() {
    let fixture = tempfile::tempdir().unwrap();
    let dir = fixture.path().join("work");
    std::fs::create_dir_all(&dir).unwrap();
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    for shell in shells() {
        for command in CASES {
            let payload = cursor_payload(command, &dir.display().to_string());
            let out = hook(&payload, shell, fixture.path());
            assert_eq!(out.status.code(), Some(0), "{shell}: {command}");
            let parsed: serde_json::Value =
                serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
                    panic!("bad hook output for {command:?}: {e}\n{}", String::from_utf8_lossy(&out.stdout))
                });
            let rewritten = parsed
                .pointer("/hookSpecificOutput/updatedInput/command")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| {
                    panic!(
                        "not rewritten in {shell}: {command}\n{}",
                        String::from_utf8_lossy(&out.stdout)
                    )
                });
            assert!(rewritten.contains("sqz compress"), "{shell}: {command}: {rewritten}");
            let (want_status, want_out) = run(shell, command, &dir, &home);
            let (got_status, got_out) = run(shell, &rewritten, &dir, &home);
            assert_eq!(
                got_status, want_status,
                "{shell}: {command:?}\nrewritten: {rewritten}\nstatus: want {want_status}, got {got_status}\nwant out: {want_out:?}\ngot out: {got_out:?}"
            );
            for line in want_out.lines() {
                assert!(
                    got_out.contains(line),
                    "{shell}: {command:?}\nrewritten: {rewritten}\nmissing line {line:?} in:\n{got_out}"
                );
            }
        }
    }
}
