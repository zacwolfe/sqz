//! Claude Code PostToolUse: shrink the results the PreToolUse rewrite
//! left alone. That is Bash output, and `Read` file content — for a
//! read, only `file.content` is replaced, because the rest of the
//! payload feeds Claude Code's edit tracking.

use crate::cli_proxy::{catch_panic, CliProxy, InterceptOptions};
use sqz_engine::PostToolUseBody;

/// Below this many tokens saved, the original result is kept.
const MIN_SAVING_TOKENS: usize = 16;

/// Extensions that hold structured data. A reflow, refill or re-indent
/// of one of them changes the document, not its presentation, so these
/// reads are left byte exact.
const STRUCTURED_EXTENSIONS: &[&str] = &[
    "json", "jsonc", "jsonl", "ndjson", "yaml", "yml", "toml", "ini",
    "csv", "tsv", "xml",
];

/// Whether a read holds structured data, which the hook must not touch.
/// The extension is the cheap signal; the content check catches data
/// that lives in a file whose extension says nothing.
fn is_structured_read(path: &str, text: &str) -> bool {
    let lowered = path.to_ascii_lowercase();
    let ext = lowered.rsplit('.').next().unwrap_or_default();
    if lowered.contains('.') && STRUCTURED_EXTENSIONS.contains(&ext) {
        return true;
    }
    sqz_engine::ToonEncoder::is_json(text)
}

/// Put compressed text back where the tool put it, touching nothing else.
/// A Read result feeds Claude Code's edit tracking, so only `file.content`
/// may change; `filePath`, `numLines`, `startLine`, `totalLines` and the
/// outer `type` must survive untouched.
fn write_back_read(
    response: &mut serde_json::Map<String, serde_json::Value>,
    text: String,
) -> bool {
    let file = response.get_mut("file").and_then(|f| f.as_object_mut());
    let Some(file) = file else {
        return false;
    };
    file.insert("content".to_string(), serde_json::Value::String(text));
    true
}

/// Whether `compressed` keeps every line of `original` in the same place.
/// ANSI stripping is the only difference allowed: a dropped, added,
/// reordered or rewritten line would break edit tracking. Load-bearing,
/// not decorative — it is the last gate before the reply goes out.
fn keeps_every_line(original: &str, compressed: &str) -> bool {
    let original_lines: Vec<&str> = original.split('\n').collect();
    let compressed_lines: Vec<&str> = compressed.split('\n').collect();
    if original_lines.len() != compressed_lines.len() {
        return false;
    }
    original_lines.iter().zip(&compressed_lines).all(|(orig, got)| {
        *orig == *got || crate::vizit::strip_ansi(orig) == *got
    })
}

/// The hook's JSON reply, or `None` to leave the result as it is.
pub fn claude_post_tool_use(input: &str) -> Option<String> {
    let proxy = CliProxy::new().ok()?;
    claude_post_tool_use_with(input, &proxy)
}

/// The same, with a caller-supplied engine, so tests never touch `~/.sqz`.
fn claude_post_tool_use_with(input: &str, proxy: &CliProxy) -> Option<String> {
    let target = sqz_engine::claude_post_tool_use_target(input)?;
    // Never answer a hook with a `§ref`: commit c2a887c made this
    // unconditional, and a Read result is content the model has to see
    // literally, so L1/L2 dedup stays off for both Shell and Read.
    let opts = InterceptOptions { no_cache: true, ..InterceptOptions::from_env() };
    let mut response = target.response;
    let mut changed = false;
    match target.body {
        PostToolUseBody::Shell => {
            for field in ["stdout", "stderr"] {
                let text = response.get(field).and_then(|v| v.as_str());
                let Some(text) = text else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                let before = text.len();
                let run = || {
                    proxy.intercept_output_with_options(
                        &target.label,
                        text,
                        opts,
                    )
                };
                let compressed = catch_panic(run).ok()?;
                let saved = before.saturating_sub(compressed.len()) / 4;
                if saved >= MIN_SAVING_TOKENS {
                    response.insert(field.to_string(), compressed.into());
                    changed = true;
                }
            }
        }
        PostToolUseBody::ReadFile => {
            // Both fields are read out before the reply is mutated.
            let (path, text) = {
                let file = response.get("file");
                let path = file
                    .and_then(|f| f.get("filePath"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let text = file
                    .and_then(|f| f.get("content"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                (path, text)
            };
            if let Some(text) = text {
                let structured = is_structured_read(&path, &text);
                if !text.is_empty() && !structured {
                    // A Read result is file content. Every lossy stage
                    // (condense, truncate, fold, TOON) would move lines
                    // and break edit tracking, so the read path asks for
                    // the lossless pipeline: ANSI stripping only.
                    // `keeps_every_line` then re-checks the result line
                    // by line and refuses the reply if anything moved.
                    let read_opts = InterceptOptions {
                        lossless: true,
                        abbreviate: false,
                        ..opts
                    };
                    let run = || {
                        proxy.intercept_output_with_options(
                            &target.label,
                            &text,
                            read_opts,
                        )
                    };
                    let compressed = catch_panic(run).ok()?;
                    let saved = text.len().saturating_sub(compressed.len()) / 4;
                    if saved >= MIN_SAVING_TOKENS
                        && keeps_every_line(&text, &compressed)
                        && write_back_read(&mut response, compressed)
                    {
                        changed = true;
                    }
                }
            }
        }
    }
    if !changed {
        return None;
    }
    let reply = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PostToolUse",
            "updatedToolOutput": response,
        }
    });
    serde_json::to_string(&reply).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn test_proxy(dir: &TempDir) -> CliProxy {
        let engine = sqz_engine::SqzEngine::with_preset_and_store(
            sqz_engine::Preset::default(),
            &dir.path().join("sessions.db"),
        )
        .expect("engine");
        CliProxy::with_engine(engine)
    }

    /// A Read payload the engine accepts. Built with serde so the escape
    /// bytes in `content` are encoded the way JSON requires.
    fn read_payload(path: &str, content: &str, lines: usize) -> String {
        let file = serde_json::json!({
            "filePath": path,
            "content": content,
            "numLines": lines,
            "startLine": 1,
            "totalLines": lines,
        });
        let payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_response": {"type": "text", "file": file},
        });
        serde_json::to_string(&payload).unwrap()
    }

    /// `count` lines of green-padded text, each with real escape bytes.
    fn ansi_lines(count: usize) -> String {
        (0..count)
            .map(|i| format!("\x1b[32mline {i}: {}\x1b[0m\n", "x".repeat(40)))
            .collect()
    }

    fn content_of(reply: &str) -> String {
        let json: serde_json::Value = serde_json::from_str(reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        out["file"]["content"].as_str().unwrap().to_string()
    }

    #[test]
    fn read_reply_keeps_every_line() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = ansi_lines(200);
        let payload = read_payload("test.txt", &content, 200);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy);
        let reply = reply.expect("ANSI-only read saved nothing");
        let got = content_of(&reply);

        let before: Vec<&str> = content.split('\n').collect();
        let after: Vec<&str> = got.split('\n').collect();
        assert_eq!(before.len(), after.len(), "line count changed");
        for (i, (orig, line)) in before.iter().zip(&after).enumerate() {
            assert_eq!(crate::vizit::strip_ansi(orig), *line, "line {i}");
        }
        assert!(!got.contains('\x1b'), "an escape survived the hook");

        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(out["file"]["filePath"].as_str(), Some("test.txt"));
        assert_eq!(out["file"]["numLines"].as_i64(), Some(200));
        assert_eq!(out["file"]["startLine"].as_i64(), Some(1));
        assert_eq!(out["file"]["totalLines"].as_i64(), Some(200));
        assert_eq!(out["type"].as_str(), Some("text"));
        let event = json["hookSpecificOutput"]["hookEventName"].as_str();
        assert_eq!(event, Some("PostToolUse"));
    }

    #[test]
    fn plain_read_saves_nothing_and_is_left_alone() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content: String = (0..60)
            .map(|i| format!("line {i}: {}\n", "word ".repeat(12)))
            .collect();
        assert!(content.len() > 2_000, "fixture below the hook floor");
        let payload = read_payload("test.txt", &content, 60);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        // Nothing to strip, so there is nothing to save and no reply.
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    #[test]
    fn structured_read_is_left_alone() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        assert!(is_structured_read("config.yaml", "key: value"));
        assert!(is_structured_read("funding.JSON", "{}"));
        assert!(is_structured_read("data.ndjson", ""));
        assert!(is_structured_read("notes.txt", "{\"a\": 1}"));
        assert!(!is_structured_read("notes.txt", "plain prose"));
        assert!(!is_structured_read("main.rs", "fn main() {}"));

        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // YAML carrying ANSI: the escapes would otherwise be stripped.
        let yaml: String = (0..160)
            .map(|i| {
                if i % 17 == 0 {
                    format!("\x1b[31mkey{i}: value {i}\x1b[0m\n")
                } else {
                    format!("key{i}: value {i}\n")
                }
            })
            .collect();
        assert!(yaml.len() > 2_000, "fixture below the hook floor");
        let payload = read_payload("config.yaml", &yaml, 160);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());

        // A JSON read is refused on its extension alone, even though
        // stripping its escapes would have saved plenty.
        let json: String = (0..140)
            .map(|i| format!("\x1b[36m{{\"k{i}\": {i}}},\x1b[0m\n"))
            .collect();
        assert!(json.len() > 2_000, "fixture below the hook floor");
        let payload = read_payload("funding.json", &json, 140);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    #[test]
    fn ansi_read_keeps_line_count() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // A line that is nothing but an escape strips to an empty line,
        // which is still a line where the model expects one.
        let mut content = String::from("\x1b[0m\n");
        content.push_str(&ansi_lines(90));
        let payload = read_payload("log.txt", &content, 91);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy);
        let reply = reply.expect("ANSI-only read saved nothing");
        let got = content_of(&reply);
        let before: Vec<&str> = content.split('\n').collect();
        let after: Vec<&str> = got.split('\n').collect();
        assert_eq!(before.len(), 92);
        assert_eq!(before.len(), after.len());
        assert!(got.len() < content.len());
        assert_eq!(after[0], "", "the escape-only line kept its place");
    }

    #[test]
    fn keeps_every_line_rejects_real_damage() {
        let original = "alpha\nbeta\ngamma\n";
        assert!(keeps_every_line(original, original));
        assert!(!keeps_every_line(original, "alpha\nbeta\n"));
        assert!(!keeps_every_line(original, "alpha\nbeta\ngamma\ndelta\n"));
        assert!(!keeps_every_line(original, "alpha\nBETA\ngamma\n"));
        assert!(!keeps_every_line(original, "alpha\nbeta\ngamma"));
        assert!(keeps_every_line(
            "\x1b[31mred\x1b[0m\nplain\n",
            "red\nplain\n"
        ));
    }
}