//! Claude Code PostToolUse: shrink the results the PreToolUse rewrite
//! left alone. That is Bash output, `Read` file content, and MCP
//! results. For a read, only `file.content` is replaced, because the
//! rest of the payload feeds Claude Code's edit tracking; for MCP, only
//! the `type: "text"` blocks inside `content` are replaced, so image
//! blocks and every sibling key survive byte exact.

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
fn write_back_read(response: &mut serde_json::Value, text: String) -> bool {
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

/// Replace the `text` of one content block, wherever the blocks live:
/// directly in a bare array response, or under `content` in an object.
/// Only `text` changes; the block keeps its `type` and every other key.
fn write_back_block(response: &mut serde_json::Value, idx: usize, text: String) -> bool {
    let blocks = match response {
        serde_json::Value::Array(arr) => Some(arr),
        serde_json::Value::Object(obj) => obj.get_mut("content").and_then(|c| c.as_array_mut()),
        _ => None,
    };
    let Some(blocks) = blocks else {
        return false;
    };
    let Some(block) = blocks.get_mut(idx).and_then(|b| b.as_object_mut()) else {
        return false;
    };
    block.insert("text".to_string(), serde_json::Value::String(text));
    true
}

/// The `content` a Read reply now holds, so a caller can log the saving
/// against the text that actually goes out.
fn written_read_text(response: &serde_json::Value) -> Option<&str> {
    response
        .get("file")
        .and_then(|f| f.get("content"))
        .and_then(|v| v.as_str())
}

/// The `text` the block at `idx` now holds, read back the same way
/// [`write_back_block`] wrote it: directly in a bare array response, or
/// under `content` in an object.
fn written_block_text(response: &serde_json::Value, idx: usize) -> Option<&str> {
    let blocks = match response {
        serde_json::Value::Array(arr) => Some(arr.as_slice()),
        serde_json::Value::Object(obj) => obj
            .get("content")
            .and_then(|c| c.as_array())
            .map(Vec::as_slice),
        _ => None,
    }?;
    blocks.get(idx)?.get("text")?.as_str()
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
                    response[field] = compressed.into();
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
                    let saved = text.len().saturating_sub(compressed.len());
                    if saved / 4 >= MIN_SAVING_TOKENS
                        && keeps_every_line(&text, &compressed)
                        && write_back_read(&mut response, compressed)
                    {
                        // Log only now that the text is in the reply, and
                        // read it back out of the reply rather than cloning
                        // it: the row then describes the bytes that actually
                        // go out, for a reply the hook really sends.
                        if let Some(written) = written_read_text(&response) {
                            proxy.log_hook_saving(&target.label, &text, written, "read_hook");
                        }
                        changed = true;
                    }
                }
            }
        }
        PostToolUseBody::McpText => {
            // MCP results carry their text in `content` blocks, and a
            // block may be an image or another non-text type that must
            // survive byte exact. The lossless pipeline (ANSI stripping
            // and custom transforms only) is the same one the Read path
            // uses: no line moves, nothing is condensed away.
            let mcp_opts = InterceptOptions {
                lossless: true,
                abbreviate: false,
                ..opts
            };
            // Collect first, rewrite after: the response is mutated in
            // place, and no borrow of it may outlive that.
            let texts: Vec<(usize, String)> = match &response {
                serde_json::Value::Object(obj) => obj
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|blocks| text_blocks(blocks))
                    .unwrap_or_default(),
                serde_json::Value::Array(blocks) => text_blocks(blocks),
                _ => Vec::new(),
            };
            let mut compressed_blocks = Vec::new();
            let mut saved_total = 0usize;
            for (idx, text) in &texts {
                if text.is_empty() {
                    continue;
                }
                let before = text.len();
                let run = || {
                    proxy.intercept_output_with_options(&target.label, text, mcp_opts)
                };
                let compressed = catch_panic(run).ok()?;
                // Pretty-printed JSON is the lossless lever here: drop the
                // whitespace outside strings, keeping every key and number
                // byte for byte.
                let compressed = strip_json_whitespace(&compressed).unwrap_or(compressed);
                let saved = before.saturating_sub(compressed.len());
                saved_total = saved_total.saturating_add(saved);
                compressed_blocks.push((*idx, compressed));
            }
            // The saving is judged on the whole result, not one block:
            // a payload of several small savings is still worth a reply.
            if saved_total / 4 >= MIN_SAVING_TOKENS {
                let mut wrote_all = true;
                for (idx, compressed) in compressed_blocks {
                    // The block's own original, so each logged saving is
                    // paired with the text that gave the bytes up.
                    let original = texts
                        .iter()
                        .find(|(i, _)| *i == idx)
                        .map(|(_, t)| t.as_str());
                    // A block whose write-back failed logged nothing: its
                    // saving never reached the reply.
                    if !write_back_block(&mut response, idx, compressed) {
                        wrote_all = false;
                        continue;
                    }
                    if let (Some(original), Some(written)) =
                        (original, written_block_text(&response, idx))
                    {
                        proxy.log_hook_saving(&target.label, original, written, "mcp_hook");
                    }
                }
                changed = wrote_all;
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

/// The `text` of every `type: "text"` block, with its index. Blocks of
/// any other type, and text blocks whose `text` is not a string, are
/// skipped: they are not the hook's to rewrite.
fn text_blocks(blocks: &[serde_json::Value]) -> Vec<(usize, String)> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(idx, block)| {
            let is_text = block.get("type").and_then(|t| t.as_str()) == Some("text");
            let text = block.get("text").and_then(|t| t.as_str())?;
            is_text.then(|| (idx, text.to_string()))
        })
        .collect()
}

/// Drop the whitespace that sits outside JSON strings, without
/// reordering anything. A scanner, not a parse-and-reserialize: this
/// workspace's `serde_json` has no `preserve_order`, so re-serializing a
/// `Value` would sort object keys and rewrite numbers. `None` when the
/// text is not JSON, when nothing would change, or when the candidate
/// does not parse to a `Value` equal to the original's.
fn strip_json_whitespace(text: &str) -> Option<String> {
    let original = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for c in text.chars() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
        } else {
            match c {
                '"' => {
                    in_string = true;
                    out.push(c);
                }
                // Whitespace between tokens carries no meaning in JSON.
                ' ' | '\t' | '\r' | '\n' => {}
                _ => out.push(c),
            }
        }
    }
    if out == *text {
        return None;
    }
    let candidate = serde_json::from_str::<serde_json::Value>(&out).ok()?;
    if candidate == original {
        Some(out)
    } else {
        None
    }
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

    /// An MCP payload the engine accepts: a response object whose
    /// `content` holds the given blocks.
    fn mcp_payload(blocks: serde_json::Value) -> String {
        let payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "mcp__github__search_code",
            "tool_response": {"content": blocks, "isError": false},
        });
        serde_json::to_string(&payload).unwrap()
    }

    fn mcp_text_block(text: &str) -> serde_json::Value {
        serde_json::json!({"type": "text", "text": text})
    }

    #[test]
    fn mcp_reply_rewrites_only_text_blocks() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let first = ansi_lines(200);
        let last = ansi_lines(200);
        let image = serde_json::json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="},
        });
        let payload = mcp_payload(serde_json::json!([
            mcp_text_block(&first),
            image.clone(),
            mcp_text_block(&last),
        ]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy);
        let reply = reply.expect("ANSI-laden MCP result saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            json["hookSpecificOutput"]["hookEventName"].as_str(),
            Some("PostToolUse")
        );
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(out["isError"].as_bool(), Some(false), "sibling keys must survive");
        let blocks = out["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 3, "block count changed");
        assert_eq!(&blocks[1], &image, "the image block must be byte-identical");
        assert_eq!(blocks[0]["type"].as_str(), Some("text"));
        assert_eq!(blocks[2]["type"].as_str(), Some("text"));
        // Line-for-line ANSI stripping, the same contract as the Read path.
        let got0 = blocks[0]["text"].as_str().unwrap();
        let got2 = blocks[2]["text"].as_str().unwrap();
        let before: Vec<&str> = first.split('\n').collect();
        let after: Vec<&str> = got0.split('\n').collect();
        assert_eq!(before.len(), after.len(), "line count changed");
        for (i, (orig, line)) in before.iter().zip(&after).enumerate() {
            assert_eq!(crate::vizit::strip_ansi(orig), *line, "line {i}");
        }
        assert!(!got0.contains('\x1b') && !got2.contains('\x1b'), "an escape survived");
    }

    #[test]
    fn mcp_bare_array_reply_stays_an_array() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text = ansi_lines(200);
        let payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "mcp__github__search_code",
            "tool_response": [mcp_text_block(&text)],
        })
        .to_string();
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert!(out.is_array(), "the array shape must survive: {out}");
        let blocks = out.as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert!(!blocks[0]["text"].as_str().unwrap().contains('\x1b'));
    }

    #[test]
    fn mcp_result_under_the_saving_floor_is_left_alone() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        // Three ANSI lines: 27 escape bytes, 6 tokens, under the floor.
        let text = "\x1b[32mok\x1b[0m\n".repeat(3);
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    #[test]
    fn mcp_clean_text_saves_nothing_and_is_left_alone() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text: String = (0..60)
            .map(|i| format!("line {i}: {}\n", "word ".repeat(12)))
            .collect();
        assert!(text.len() > 2_000, "fixture below the hook floor");
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        // Nothing to strip, so there is nothing to save and no reply.
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    /// The scanner's own contract: whitespace outside strings drops,
    /// whitespace inside stays, and anything that is not JSON, already
    /// minified, or that would change the parsed value stays as is.
    #[test]
    fn strip_json_whitespace_is_escape_and_order_safe() {
        // Whitespace outside strings drops; the candidate parses equal.
        assert_eq!(
            strip_json_whitespace("{ \"a\" : 1,\n  \"b\": [1, 2] }").as_deref(),
            Some("{\"a\":1,\"b\":[1,2]}")
        );
        // Already minified: nothing to do.
        assert_eq!(strip_json_whitespace("{\"a\":1}"), None);
        // Not JSON at all, so the text is not the hook's to change.
        assert_eq!(
            strip_json_whitespace("| a | b |\n| --- | --- |\n| 1 | 2 |"),
            None
        );
        // An escaped quote does not end the string; the space inside it
        // survives byte for byte.
        assert_eq!(
            strip_json_whitespace("{ \"k\": \"say \\\"hi\\\" there\" }").as_deref(),
            Some("{\"k\":\"say \\\"hi\\\" there\"}")
        );
        // A doubled backslash is one escape, so the string stays open and
        // its spaces survive; a `\uXXXX` sequence carries no whitespace.
        assert_eq!(
            strip_json_whitespace("{ \"k\": \"a\\\\ b\", \"u\": \"\\u00e9\" }").as_deref(),
            Some("{\"k\":\"a\\\\ b\",\"u\":\"\\u00e9\"}")
        );
    }

    /// A number keeps its exact digits: the scanner never touches a
    /// token, so `1.000000000000000000001` comes back byte for byte.
    #[test]
    fn strip_json_whitespace_keeps_number_formatting() {
        assert_eq!(
            strip_json_whitespace("{\n  \"n\": 1.000000000000000000001\n}").as_deref(),
            Some("{\"n\":1.000000000000000000001}")
        );
    }

    #[test]
    fn mcp_pretty_json_block_is_minified_in_place() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        // Keys out of alphabetical order on purpose: a parse-and-
        // reserialize would sort them, the scanner must not.
        let pretty = format!(
            "[\n{}\n]",
            (0..10)
                .map(|i| format!(
                    "  {{\n    \"zebra\": \"hello  world {i}\",\n    \"apple\": \"say \\\"hi\\\"\",\n    \"slash\": \"back \\\\ slash\",\n    \"newline\": \"one\\ntwo\",\n    \"unicode\": \"héllo wörld\",\n    \"alpha\": {i}\n  }}"
                ))
                .collect::<Vec<_>>()
                .join(",\n")
        );
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&pretty)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(out["isError"].as_bool(), Some(false), "sibling keys must survive");
        let got = out["content"][0]["text"].as_str().unwrap();

        let expected = format!(
            "[{}]",
            (0..10)
                .map(|i| format!(
                    "{{\"zebra\":\"hello  world {i}\",\"apple\":\"say \\\"hi\\\"\",\"slash\":\"back \\\\ slash\",\"newline\":\"one\\ntwo\",\"unicode\":\"héllo wörld\",\"alpha\":{i}}}"
                ))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(got, expected);
        assert!(got.len() < pretty.len(), "the block must come back smaller");
        let before: serde_json::Value = serde_json::from_str(&pretty).unwrap();
        let after: serde_json::Value = serde_json::from_str(got).unwrap();
        assert_eq!(before, after, "the parsed value must not move");
        // The key order and the tricky values, byte for byte.
        let zebra = got.find("\"zebra\"").unwrap();
        let apple = got.find("\"apple\"").unwrap();
        assert!(zebra < apple, "key order changed");
        assert!(got.contains("hello  world 0"), "a space inside a string moved");
        assert!(got.contains("say \\\"hi\\\""), "an escaped quote moved");
        assert!(got.contains("back \\\\ slash"), "a backslash pair moved");
        assert!(got.contains("one\\ntwo"), "an escaped newline moved");
        assert!(got.contains("héllo wörld"), "non-ASCII text moved");
    }

    #[test]
    fn mcp_json_number_survives_byte_identical() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let pretty = format!(
            "[\n{}\n]",
            (0..20)
                .map(|i| format!(
                    "  {{\n    \"n\": 1.000000000000000000001,\n    \"m\": [{i}, {i}]\n  }}"
                ))
                .collect::<Vec<_>>()
                .join(",\n")
        );
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&pretty)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let got = json["hookSpecificOutput"]["updatedToolOutput"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(got.contains("1.000000000000000000001"), "the digits moved");
        let before: serde_json::Value = serde_json::from_str(&pretty).unwrap();
        let after: serde_json::Value = serde_json::from_str(got).unwrap();
        assert_eq!(before, after, "the parsed value must not move");
    }

    #[test]
    fn mcp_markdown_table_is_left_alone() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let rows: String = (0..80)
            .map(|i| format!("| item {i} | active | {i} ms |\n"))
            .collect();
        let text = format!("| name | status | time |\n| --- | --- | --- |\n{rows}");
        assert!(text.len() > 2_000, "fixture below the hook floor");
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        // Not JSON, so whitespace removal does not apply, and clean text
        // saves nothing: no reply.
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    #[test]
    fn mcp_minified_json_sends_no_reply() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text = format!(
            "[{}]",
            (0..100)
                .map(|i| format!("{{\"id\":{i},\"name\":\"item {i}\"}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert!(text.len() > 2_000, "fixture below the hook floor");
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text)]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        // Nothing outside a string to drop, so there is nothing to save.
        assert!(claude_post_tool_use_with(&payload, &proxy).is_none());
    }

    #[test]
    fn mcp_json_block_next_to_an_image_stays_byte_exact() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let pretty = pretty_json_items(10);
        let image = serde_json::json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="},
        });
        let payload = mcp_payload(serde_json::json!([image.clone(), mcp_text_block(&pretty),]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert_eq!(out["isError"].as_bool(), Some(false), "sibling keys must survive");
        let blocks = out["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2, "block count changed");
        assert_eq!(&blocks[0], &image, "the image block must be byte-identical");
        let got = blocks[1]["text"].as_str().unwrap();
        assert_eq!(got, minified_json_items(10));
    }

    /// The round fixture: `count` objects of the audited shape, written
    /// out 2-space indented by hand. A hand-written writer, not
    /// `serde_json::to_string_pretty` on a `Value`, which would sort the
    /// keys and lose the given order.
    fn pretty_json_items(count: usize) -> String {
        let mut out = String::from("[\n");
        for n in 0..count {
            out.push_str("  {\n");
            out.push_str(&format!("    \"id\": {n},\n"));
            out.push_str(&format!("    \"name\": \"item {n}\",\n"));
            out.push_str("    \"status\": \"active\",\n");
            out.push_str("    \"tags\": [\"a\", \"b\"],\n");
            out.push_str("    \"meta\": {\n");
            out.push_str("      \"created\": \"2026-01-01\",\n");
            out.push_str(&format!("      \"owner\": \"team {}\"\n", n % 7));
            out.push_str("    }\n");
            out.push_str(if n + 1 < count { "  },\n" } else { "  }\n" });
        }
        out.push_str("]\n");
        out
    }

    /// The minified mirror of `pretty_json_items`, so a test can pin the
    /// exact bytes the hook must return.
    fn minified_json_items(count: usize) -> String {
        let mut out = String::from("[");
        for n in 0..count {
            if n > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"id\":{n},\"name\":\"item {n}\",\"status\":\"active\",\"tags\":[\"a\",\"b\"],\"meta\":{{\"created\":\"2026-01-01\",\"owner\":\"team {}\"}}}}",
                n % 7
            ));
        }
        out.push(']');
        out
    }

    /// The fixture the round asks to measure: a bare-array MCP result
    /// holding a 2-space-indented JSON array of 200 objects. The
    /// before/after byte counts printed here are the numbers recorded in
    /// the commit body.
    #[test]
    fn mcp_json_fixture_200_objects_is_minified() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text = pretty_json_items(200);
        let payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "mcp__github__search_code",
            "tool_response": [mcp_text_block(&text)],
        })
        .to_string();
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let out = &json["hookSpecificOutput"]["updatedToolOutput"];
        assert!(out.is_array(), "the array shape must survive: {out}");
        let blocks = out.as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        let got = blocks[0]["text"].as_str().unwrap();

        assert!(got.len() < text.len(), "the block must come back smaller");
        let before: serde_json::Value = serde_json::from_str(&text).unwrap();
        let after: serde_json::Value = serde_json::from_str(got).unwrap();
        assert_eq!(before, after, "the parsed value must not move");
        assert_eq!(got, minified_json_items(200), "unexpected minified form");
        println!("mcp json fixture: {} -> {} bytes", text.len(), got.len());
    }

    /// A realistic ~40KB coloured log: per-line colour codes, a timestamp,
    /// a level, and a request id. The before/after byte counts printed by
    /// this test are the saving recorded in the commit body.
    #[test]
    fn mcp_realistic_ansi_output_is_shrunk() {
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text: String = (0..350)
            .map(|i| {
                format!(
                    "\x1b[36m[2026-01-01T00:{:02}:{:02}Z]\x1b[0m \x1b[32mINFO\x1b[0m service.api: handled request id={} in {}ms\n",
                    i / 60 % 60,
                    i % 60,
                    i,
                    i % 977
                )
            })
            .collect();
        assert!(
            (30_000..60_000).contains(&text.len()),
            "fixture must stay near 40KB, got {}",
            text.len()
        );
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text)]));
        let reply = claude_post_tool_use_with(&payload, &proxy).expect("saved nothing");
        let json: serde_json::Value = serde_json::from_str(&reply).unwrap();
        let blocks = json["hookSpecificOutput"]["updatedToolOutput"]["content"]
            .as_array()
            .unwrap();
        let got = blocks[0]["text"].as_str().unwrap();
        assert!(!got.contains('\x1b'), "an escape survived");
        assert_eq!(text.split('\n').count(), got.split('\n').count(), "line count changed");
        println!("mcp ansi fixture: {} -> {} bytes", text.len(), got.len());
    }

    /// A Read saving reaches `sqz gain`. The lossless intercept returns
    /// before the pipeline logs anything, so without an explicit hook row
    /// the whole branch is invisible in the log.
    #[test]
    fn read_hook_saving_is_logged() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = ansi_lines(200);
        let payload = read_payload("test.txt", &content, 200);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy).is_some());

        let store = proxy.engine().session_store();
        let stats = store.compression_stats().unwrap();
        assert_eq!(
            stats.total_compressions, 1,
            "the hook wrote more than one row"
        );
        assert!(stats.total_tokens_in > stats.total_tokens_out);

        let (_, tokens_in, tokens_out, rows) = store
            .stage_breakdown()
            .unwrap()
            .into_iter()
            .find(|(stage, _, _, _)| stage == "read_hook")
            .expect("no read_hook row in the log");
        assert_eq!(rows, 1);
        assert!(tokens_in > tokens_out);
    }

    /// The same, for MCP: one text block gives one `mcp_hook` row, and an
    /// image block gives no row at all.
    #[test]
    fn mcp_hook_saving_is_logged() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let text = ansi_lines(200);
        let image = serde_json::json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="},
        });
        let payload = mcp_payload(serde_json::json!([mcp_text_block(&text), image]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy).is_some());

        let store = proxy.engine().session_store();
        let (_, tokens_in, tokens_out, rows) = store
            .stage_breakdown()
            .unwrap()
            .into_iter()
            .find(|(stage, _, _, _)| stage == "mcp_hook")
            .expect("no mcp_hook row in the log");
        assert_eq!(
            rows, 1,
            "one row per rewritten text block, and the image block is not one"
        );
        assert!(tokens_in > tokens_out);
        assert_eq!(
            store.compression_stats().unwrap().total_compressions,
            1,
            "the hook wrote more than one row"
        );
    }

    /// Under the saving floor both branches leave the reply alone, so
    /// neither may log a row: the model gets the original bytes and owes
    /// no saving.
    #[test]
    fn payloads_under_the_floor_log_nothing() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        std::env::remove_var("SQZ_NO_MCP_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);

        // Six escapes is 60 bytes, 15 tokens: under the 16-token floor, yet
        // still over the Read hook's 2000-char minimum.
        let mut content = String::new();
        for i in 0..60 {
            if i < 6 {
                content.push_str(&format!(
                    "\x1b[32mline {i}: {}\x1b[0m\n",
                    "word ".repeat(12)
                ));
            } else {
                content.push_str(&format!("line {i}: {}\n", "word ".repeat(12)));
            }
        }
        let read = read_payload("test.txt", &content, 60);
        assert!(
            sqz_engine::claude_post_tool_use_target(&read).is_some(),
            "Read payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&read, &proxy).is_none());

        let mcp = mcp_payload(serde_json::json!([mcp_text_block("\x1b[32mok\x1b[0m\n")]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&mcp).is_some(),
            "MCP payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&mcp, &proxy).is_none());

        let store = proxy.engine().session_store();
        assert_eq!(store.compression_stats().unwrap().total_compressions, 0);
        assert!(store.stage_breakdown().unwrap().is_empty());
    }
}
