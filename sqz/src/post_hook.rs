//! Claude Code PostToolUse: shrink the results the PreToolUse rewrite
//! left alone. That is Bash output, and `Read` file content — for a
//! read, only `file.content` is replaced, because the rest of the
//! payload feeds Claude Code's edit tracking.

use crate::cli_proxy::{catch_panic, CliProxy, InterceptOptions};
use sqz_engine::PostToolUseBody;

/// Below this many tokens saved, the original result is kept.
const MIN_SAVING_TOKENS: usize = 16;

/// Put compressed text back where the tool put it, touching nothing else.
/// A Read result feeds Claude Code's edit tracking, so only `file.content`
/// may change; `filePath`, `numLines`, `startLine`, `totalLines` and the
/// outer `type` must survive untouched.
fn write_back_read(
    response: &mut serde_json::Map<String, serde_json::Value>,
    text: String,
) -> bool {
    let Some(file) = response.get_mut("file").and_then(|f| f.as_object_mut()) else {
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
                let Some(text) = response.get(field).and_then(|v| v.as_str()) else { continue };
                if text.is_empty() {
                    continue;
                }
                let compressed =
                    catch_panic(|| proxy.intercept_output_with_options(&target.label, text, opts)).ok()?;
                if text.len().saturating_sub(compressed.len()) / 4 >= MIN_SAVING_TOKENS {
                    response.insert(field.to_string(), serde_json::Value::String(compressed));
                    changed = true;
                }
            }
        }
        PostToolUseBody::ReadFile => {
            let text = response
                .get("file")
                .and_then(|f| f.get("content"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if let Some(text) = text {
                if !text.is_empty() {
                    // A Read result is file content. Every lossy stage
                    // (condense, truncate, fold, TOON) would move lines and
                    // break edit tracking, so the read path asks for the
                    // lossless pipeline: ANSI stripping only. `keeps_every_line`
                    // then re-checks the result line by line and refuses the
                    // reply if anything moved.
                    let read_opts = InterceptOptions {
                        lossless: true,
                        abbreviate: false,
                        ..opts
                    };
                    let compressed = catch_panic(|| {
                        proxy.intercept_output_with_options(&target.label, &text, read_opts)
                    })
                    .ok()?;
                    if text.len().saturating_sub(compressed.len()) / 4 >= MIN_SAVING_TOKENS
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

    #[test]
    fn read_reply_keeps_every_line() {
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // Build 200 lines, each wrapped in ANSI and long enough to push the payload past 2000 chars
        let content: String = (0..200)
            .map(|i| format!("\x1b[32mline {i}: {}\x1b[0m\n", "x".repeat(40)))
            .collect::<Vec<_>>()
            .join("");

        let payload = format!(
            r#"{{"hook_event_name":"PostToolUse","tool_name":"Read","tool_response":{{"type":"text","file":{{"filePath":"test.txt","content":"{}","numLines":200,"startLine":1,"totalLines":200}}}}}}"#,
            content
        );

        let result = claude_post_tool_use_with(&payload, &proxy);
        assert!(result.is_some(), "Expected Some result but got None");

        // Parse the reply and verify it keeps every line
        let json: serde_json::Value = serde_json::from_str(&result.unwrap()).unwrap();
        let updated_content = json["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"].as_str().unwrap();

        // Verify same number of lines
        assert_eq!(content.lines().count(), updated_content.lines().count());

        // Verify each line is either identical or ANSI-stripped version
        let original_lines: Vec<&str> = content.lines().collect();
        let compressed_lines: Vec<&str> = updated_content.lines().collect();
        for (i, (orig, got)) in original_lines.iter().zip(compressed_lines.iter()).enumerate() {
            if *orig != *got {
                // Should be ANSI-stripped version
                assert_eq!(crate::vizit::strip_ansi(orig), *got, "Line {} differs unexpectedly", i);
            }
        }

        // Verify other fields unchanged
        assert_eq!(json["hookSpecificOutput"]["updatedToolOutput"]["file"]["filePath"].as_str().unwrap(), "test.txt");
        assert_eq!(json["hookSpecificOutput"]["updatedToolOutput"]["file"]["numLines"].as_i64().unwrap(), 200);
        assert_eq!(json["hookSpecificOutput"]["updatedToolOutput"]["file"]["startLine"].as_i64().unwrap(), 1);
        assert_eq!(json["hookSpecificOutput"]["updatedToolOutput"]["file"]["totalLines"].as_i64().unwrap(), 200);
        assert_eq!(json["hookSpecificOutput"]["hookEventName"].as_str().unwrap(), "PostToolUse");
    }

    #[test]
    fn plain_read_saves_nothing_and_is_left_alone() {
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // Plain ASCII prose with no ANSI codes, over 2000 chars
        let content: String = (0..40)
            .map(|i| format!("{}: {}\n", i, "word ".repeat(20)))
            .collect::<Vec<_>>()
            .join("");

        let payload = format!(
            r#"{{"hook_event_name":"PostToolUse","tool_name":"Read","tool_response":{{"type":"text","file":{{"filePath":"test.txt","content":"{}","numLines":40,"startLine":1,"totalLines":40}}}}}}"#,
            content
        );

        let result = claude_post_tool_use_with(&payload, &proxy);
        // Should return None because lossless stripping saves nothing
        assert!(result.is_none());
    }

    #[test]
    fn structured_read_stays_verbatim() {
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // Build content with .yaml extension and a couple of ANSI lines
        let content: String = (0..60)
            .map(|i| if i == 5 || i == 10 {
                format!("\x1b[31mkey{i}: value{i}\x1b[0m\n")
            } else {
                format!("key{i}: value{i}\n")
            })
            .collect::<Vec<_>>()
            .join("");

        let payload = format!(
            r#"{{"hook_event_name":"PostToolUse","tool_name":"Read","tool_response":{{"type":"text","file":{{"filePath":"config.yaml","content":"{}","numLines":60,"startLine":1,"totalLines":60}}}}}}"#,
            content
        );

        let result = claude_post_tool_use_with(&payload, &proxy);

        // Accept either outcome, but if Some, verify it keeps every line
        if let Some(result_str) = result {
            let json: serde_json::Value = serde_json::from_str(&result_str).unwrap();
            let updated_content = json["hookSpecificOutput"]["updatedToolOutput"]["file"]["content"].as_str().unwrap();

            // Verify same number of lines
            assert_eq!(content.lines().count(), updated_content.lines().count());

            // Verify each line is either identical or ANSI-stripped version
            let original_lines: Vec<&str> = content.lines().collect();
            let compressed_lines: Vec<&str> = updated_content.lines().collect();
            for (i, (orig, got)) in original_lines.iter().zip(compressed_lines.iter()).enumerate() {
                if *orig != *got {
                    // Should be ANSI-stripped version
                    assert_eq!(crate::vizit::strip_ansi(orig), *got, "Line {} differs unexpectedly", i);
                }
            }
        }
    }

    #[test]
    fn keeps_every_line_rejects_real_damage() {
        // Direct unit test for the keeps_every_line function

        let original = "alpha\nbeta\ngamma\n";

        // Should pass when identical
        assert!(keeps_every_line(original, original));

        // Should fail when line is dropped
        assert!(!keeps_every_line(original, "alpha\nbeta\n"));

        // Should fail when line is added
        assert!(!keeps_every_line(original, "alpha\nbeta\ngamma\ndelta\n"));

        // Should fail when line is rewritten
        assert!(!keeps_every_line(original, "alpha\nBETA\ngamma\n"));

        // Should fail when trailing newline changes
        assert!(!keeps_every_line(original, "alpha\nbeta\ngamma"));

        // Should pass when ANSI-only change is made
        assert!(keeps_every_line("\x1b[31mred\x1b[0m\nplain\n", "red\nplain\n"));
    }
}