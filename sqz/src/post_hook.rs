//! Claude Code PostToolUse: shrink the results the PreToolUse rewrite
//! left alone. That is Bash output, `Read` file content, and MCP
//! results. For a read, only `file.content` is replaced, because the
//! rest of the payload feeds Claude Code's edit tracking; for MCP, only
//! the `type: "text"` blocks inside `content` are replaced, so image
//! blocks and every sibling key survive byte exact.
//!
//! A third path is opt-in: with `SQZ_READ_DEDUP=1`, a Read whose bytes
//! are unchanged since this conversation's last read of the same
//! (session, agent, path, range) key is replaced by a one-line stub
//! before the lossless pass runs.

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
    // Read dedup is opt-in, and the flag is read once per hook call.
    let read_dedup = read_dedup_enabled(std::env::var("SQZ_READ_DEDUP").ok().as_deref());
    claude_post_tool_use_with(input, &proxy, read_dedup)
}

/// The same, with a caller-supplied engine, so tests never touch `~/.sqz`.
fn claude_post_tool_use_with(input: &str, proxy: &CliProxy, read_dedup: bool) -> Option<String> {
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
            // Opt-in dedup, decided before the lossless pass: when the
            // bytes match this conversation's last read of the same
            // (session, agent, path, range) key, a stub replaces the
            // content and the lossless pass is skipped entirely.
            let mut stubbed = false;
            if read_dedup {
                if let (Some(key), Some(text)) = (read_dedup_key(input), text.as_deref()) {
                    stubbed =
                        try_stub_unchanged_read(&mut response, proxy, &target.label, &key, text);
                }
            }
            if stubbed {
                changed = true;
            } else if let Some(text) = text {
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

/// Whether read dedup is on: `SQZ_READ_DEDUP` trimmed to `1` or `true`
/// (any case). Unset, empty, or anything else is off.
fn read_dedup_enabled(value: Option<&str>) -> bool {
    let Some(v) = value.map(str::trim) else {
        return false;
    };
    v == "1" || v.eq_ignore_ascii_case("true")
}

/// One Read's dedup identity. `session_id` scopes it to a conversation.
/// `agent_id` is in the key because a subagent's hook input carries its
/// parent's `session_id` but not its parent's context: keyed on session
/// alone, a subagent's first Read of a file the parent had read came back
/// as a stub, and the subagent could not see the file. `offset` and
/// `limit` are in the key because a window is not a repeat of the whole
/// file. Content equality is checked by hash under this key.
#[derive(Debug, PartialEq)]
struct ReadDedupKey {
    session_id: String,
    agent_id: String,
    path: String,
    offset: i64,
    limit: i64,
}

/// The dedup key a PostToolUse input names, or `None` when the payload
/// carries no `session_id`: without one, nothing can be keyed to a
/// conversation and the read must pass through. A missing `agent_id`
/// means the main agent; a missing `offset` or `limit` becomes -1, the
/// sentinel whole-file reads are stored under.
fn read_dedup_key(input: &str) -> Option<ReadDedupKey> {
    let value: serde_json::Value = serde_json::from_str(input).ok()?;
    let session_id = value.get("session_id")?.as_str()?.to_string();
    let agent_id = value
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let tool_input = value.get("tool_input")?;
    let path = tool_input.get("file_path")?.as_str()?.to_string();
    let window = |field: &str| tool_input.get(field).and_then(|v| v.as_i64()).unwrap_or(-1);
    Some(ReadDedupKey {
        session_id,
        agent_id,
        path,
        offset: window("offset"),
        limit: window("limit"),
    })
}

/// Decide one read against the store, and stub the reply when the bytes
/// are unchanged since this conversation's last read of the key. Returns
/// whether the reply was stubbed; only `file.content` is replaced, so
/// every sibling key survives byte exact. Any store error passes the
/// read through: a broken dedup table must never block a Read.
fn try_stub_unchanged_read(
    response: &mut serde_json::Value,
    proxy: &CliProxy,
    label: &str,
    key: &ReadDedupKey,
    text: &str,
) -> bool {
    let store = proxy.engine().session_store();
    let sha = sqz_engine::CacheManager::sha256_hex(text.as_bytes());
    let row = match store.read_seen_get(
        &key.session_id,
        &key.agent_id,
        &key.path,
        key.offset,
        key.limit,
    ) {
        Ok(row) => row,
        Err(_) => return false,
    };
    let Some(row) = row else {
        // First read of this key: record the bytes, send them in full.
        upsert_read_seen(store, key, &sha, false);
        return false;
    };
    if row.sha256 != sha || row.stubbed {
        // The file changed since the last read, or the last reply was a
        // stub and the conversation is owed the real text again: record
        // the bytes and send them in full.
        upsert_read_seen(store, key, &sha, false);
        return false;
    }
    let num_lines = response
        .get("file")
        .and_then(|f| f.get("numLines"))
        .and_then(|v| v.as_i64())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| text.lines().count() as i64);
    let stub = format!(
        "[sqz] {} is unchanged since your last Read of it in this conversation \
         ({} lines, sha256 {}). Its text is above. To see it again, Read it again.",
        key.path,
        num_lines,
        &sha[..12]
    );
    if !write_back_read(response, stub.clone()) {
        return false;
    }
    upsert_read_seen(store, key, &sha, true);
    proxy.log_hook_saving(label, text, &stub, "read_dedup");
    true
}

/// Record the read-dedup row. Best effort: a store error here must not
/// turn a finished decision into a blocked Read.
fn upsert_read_seen(
    store: &sqz_engine::SessionStore,
    key: &ReadDedupKey,
    sha256: &str,
    stubbed: bool,
) {
    let _ = store.read_seen_upsert(
        &key.session_id,
        &key.agent_id,
        &key.path,
        key.offset,
        key.limit,
        sha256,
        stubbed,
    );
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false);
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());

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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false);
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false);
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
        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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

        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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
        let reply = claude_post_tool_use_with(&payload, &proxy, false).expect("saved nothing");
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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_some());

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
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_some());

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
        assert!(claude_post_tool_use_with(&read, &proxy, false).is_none());

        let mcp = mcp_payload(serde_json::json!([mcp_text_block("\x1b[32mok\x1b[0m\n")]));
        assert!(
            sqz_engine::claude_post_tool_use_target(&mcp).is_some(),
            "MCP payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&mcp, &proxy, false).is_none());

        let store = proxy.engine().session_store();
        assert_eq!(store.compression_stats().unwrap().total_compressions, 0);
        assert!(store.stage_breakdown().unwrap().is_empty());
    }

    // ── Read dedup (SQZ_READ_DEDUP, opt-in) ─────────────────────────────

    /// A Read payload carrying the fields read dedup keys on: the
    /// conversation, the agent, and the file window the Read asked for,
    /// plus the top-level keys a real Claude Code PostToolUse input
    /// carries. `None` omits the field, so a test can leave a key
    /// unparseable; an `agent_id` also brings the subagent's
    /// `agent_type`.
    fn dedup_read_payload(
        session_id: Option<&str>,
        agent_id: Option<&str>,
        path: &str,
        content: &str,
    ) -> String {
        let mut payload = serde_json::json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "cwd": "/repo",
            "duration_ms": 1234,
            "permission_mode": "default",
            "prompt_id": "prompt-1",
            "tool_use_id": "toolu_01ABC123",
            "transcript_path": "/repo/transcripts/sess-1.jsonl",
            "tool_input": {"file_path": path},
            "tool_response": {
                "type": "text",
                "file": {
                    "filePath": path,
                    "content": content,
                    "numLines": content.lines().count(),
                    "startLine": 1,
                    "totalLines": content.lines().count(),
                },
            },
        });
        if let Some(agent) = agent_id {
            payload["agent_id"] = serde_json::Value::String(agent.to_string());
            payload["agent_type"] = serde_json::Value::String("general-purpose".to_string());
        }
        if let Some(session) = session_id {
            payload["session_id"] = serde_json::Value::String(session.to_string());
        }
        serde_json::to_string(&payload).unwrap()
    }

    /// Clean text over the engine's 2000-char read minimum, with no
    /// escape bytes: the lossless pass has nothing to strip, so any
    /// reply can only come from dedup.
    fn plain_content(tag: &str) -> String {
        (0..60)
            .map(|i| format!("line {i} {tag}: {}\n", "word ".repeat(12)))
            .collect()
    }

    #[test]
    fn read_dedup_flag_rule() {
        assert!(!read_dedup_enabled(None));
        assert!(!read_dedup_enabled(Some("")));
        assert!(!read_dedup_enabled(Some("0")));
        assert!(!read_dedup_enabled(Some("yes")));
        assert!(read_dedup_enabled(Some("1")));
        assert!(read_dedup_enabled(Some(" true ")));
        assert!(read_dedup_enabled(Some("TRUE")));
        assert!(read_dedup_enabled(Some("TrUe")));
    }

    /// Off is the default: repeated reads of the same bytes go through
    /// untouched, and nothing is recorded for dedup.
    #[test]
    fn read_dedup_off_passes_reads_through() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let payload = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
        assert!(claude_post_tool_use_with(&payload, &proxy, false).is_none());
        let store = proxy.engine().session_store();
        assert_eq!(store.compression_stats().unwrap().total_compressions, 0);
        assert!(
            store
                .read_seen_get("sess-1", "", "/repo/a.txt", -1, -1)
                .unwrap()
                .is_none(),
            "dedup off must not record a read"
        );
    }

    /// The alternating cadence: full, stub, full, stub. Each stub is
    /// answered with the real text again, so the model never sits on a
    /// stub twice in a row.
    #[test]
    fn read_dedup_repeated_reads_alternate_full_and_stub() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let payload = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );

        // Read 1: unseen key, full text passes through.
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        // Read 2: same bytes, now stubbed.
        let reply = claude_post_tool_use_with(&payload, &proxy, true)
            .expect("second read should be stubbed");
        assert!(content_of(&reply).contains("/repo/a.txt"));
        // Read 3: the stub broke the run, so the real text comes back.
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        // Read 4: stubbed again.
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_some());

        let store = proxy.engine().session_store();
        let row = store
            .read_seen_get("sess-1", "", "/repo/a.txt", -1, -1)
            .unwrap()
            .expect("the key must be recorded");
        assert!(row.stubbed, "the last reply was a stub");
    }

    /// Changed bytes are never a repeat: they go out in full and become
    /// the new baseline hash.
    #[test]
    fn read_dedup_changed_text_is_sent_in_full_and_rehashed() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let first = plain_content("alpha");
        let second = plain_content("beta");
        let payload_a = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &first);
        let payload_b = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &second);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload_a).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload_a, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&payload_b, &proxy, true).is_none());

        let store = proxy.engine().session_store();
        let sha = sqz_engine::CacheManager::sha256_hex(second.as_bytes());
        let row = store
            .read_seen_get("sess-1", "", "/repo/a.txt", -1, -1)
            .unwrap()
            .expect("the key must be recorded");
        assert_eq!(row.sha256, sha, "the stored hash must describe the new bytes");
        assert!(!row.stubbed);
        // The old bytes are no longer a repeat of the new baseline.
        assert!(claude_post_tool_use_with(&payload_a, &proxy, true).is_none());
    }

    /// Main agent and subagent are separate keys: neither stubs the
    /// other's read, in either order.
    #[test]
    fn read_dedup_subagent_and_main_reads_are_separate() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let main = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        let sub = dedup_read_payload(Some("sess-1"), Some("agent-7"), "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&sub).is_some(),
            "payload rejected before the hook ran"
        );

        // Main first, then sub: the subagent's first read is its own key,
        // so it is full text, not a stub of the main agent's read.
        assert!(claude_post_tool_use_with(&main, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&sub, &proxy, true).is_none());
        // Each agent's second read is its own repeat: stubbed.
        assert!(claude_post_tool_use_with(&sub, &proxy, true).is_some());
        assert!(claude_post_tool_use_with(&main, &proxy, true).is_some());
    }

    /// A window (offset, limit) is part of the key: a partial read is
    /// not a repeat of the whole file.
    #[test]
    fn read_dedup_range_is_part_of_the_key() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let full = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        let mut value: serde_json::Value = serde_json::from_str(&full).unwrap();
        value["tool_input"]["offset"] = serde_json::json!(10);
        value["tool_input"]["limit"] = serde_json::json!(20);
        let ranged = serde_json::to_string(&value).unwrap();
        assert!(
            sqz_engine::claude_post_tool_use_target(&ranged).is_some(),
            "payload rejected before the hook ran"
        );

        assert!(claude_post_tool_use_with(&full, &proxy, true).is_none());
        // The ranged read is a different key: full text, not a stub.
        assert!(claude_post_tool_use_with(&ranged, &proxy, true).is_none());
        // Ranged read again: now it is the repeat.
        assert!(claude_post_tool_use_with(&ranged, &proxy, true).is_some());

        let store = proxy.engine().session_store();
        assert!(
            store
                .read_seen_get("sess-1", "", "/repo/a.txt", -1, -1)
                .unwrap()
                .is_some(),
            "the whole-file key must be recorded"
        );
        assert!(
            store
                .read_seen_get("sess-1", "", "/repo/a.txt", 10, 20)
                .unwrap()
                .is_some(),
            "the ranged key must be recorded"
        );
    }

    /// Two conversations never stub each other's reads.
    #[test]
    fn read_dedup_different_sessions_never_stub_each_other() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let a = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        let b = dedup_read_payload(Some("sess-2"), None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&a).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&a, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&b, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&a, &proxy, true).is_some());
        assert!(claude_post_tool_use_with(&b, &proxy, true).is_some());
    }

    /// A payload with no session_id cannot be keyed, so it never stubs
    /// and never records a row.
    #[test]
    fn read_dedup_missing_session_id_never_stubs() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let payload = dedup_read_payload(None, None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(read_dedup_key(&payload).is_none());
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        let store = proxy.engine().session_store();
        assert_eq!(store.compression_stats().unwrap().total_compressions, 0);
    }

    /// The stub replaces `file.content` and nothing else: `filePath`,
    /// `numLines`, `startLine`, `totalLines`, the outer `type` and the
    /// reply's `hookEventName` all survive byte exact.
    #[test]
    fn read_dedup_stub_replaces_only_file_content() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let payload = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        let reply = claude_post_tool_use_with(&payload, &proxy, true)
            .expect("second read should be stubbed");

        // The exact stub the hook must send, written from the path, the
        // line count and the first 12 hex digits of the content hash.
        let sha = sqz_engine::CacheManager::sha256_hex(content.as_bytes());
        let stub = format!(
            "[sqz] /repo/a.txt is unchanged since your last Read of it in \
             this conversation (60 lines, sha256 {}). Its text is above. \
             To see it again, Read it again.",
            &sha[..12]
        );
        // The expected reply is the input's own tool_response with only
        // file.content swapped for the stub, compared as one whole value.
        let mut expected: serde_json::Value = serde_json::from_str(&payload).unwrap();
        expected["tool_response"]["file"]["content"] = serde_json::Value::String(stub);
        let stubbed: serde_json::Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(
            stubbed["hookSpecificOutput"]["hookEventName"],
            serde_json::json!("PostToolUse")
        );
        assert_eq!(
            stubbed["hookSpecificOutput"]["updatedToolOutput"],
            expected["tool_response"],
            "the stub reply must be the input's tool_response with only \
             file.content replaced"
        );
    }

    /// Only the stub writes a log row, and it claims a real saving: the
    /// pass-through reads of the same key log nothing.
    #[test]
    fn read_dedup_saving_is_logged() {
        std::env::remove_var("SQZ_NO_READ_HOOK");
        let dir = TempDir::new().unwrap();
        let proxy = test_proxy(&dir);
        let content = plain_content("alpha");
        let payload = dedup_read_payload(Some("sess-1"), None, "/repo/a.txt", &content);
        assert!(
            sqz_engine::claude_post_tool_use_target(&payload).is_some(),
            "payload rejected before the hook ran"
        );
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_none());
        assert!(claude_post_tool_use_with(&payload, &proxy, true).is_some());

        let store = proxy.engine().session_store();
        let (_, tokens_in, tokens_out, rows) = store
            .stage_breakdown()
            .unwrap()
            .into_iter()
            .find(|(stage, _, _, _)| stage == "read_dedup")
            .expect("no read_dedup row in the log");
        assert_eq!(rows, 1, "only the stubbed read logs a row");
        assert!(tokens_in > tokens_out);
        assert_eq!(
            store.compression_stats().unwrap().total_compressions,
            1,
            "the pass-through read must not log"
        );
    }
}
