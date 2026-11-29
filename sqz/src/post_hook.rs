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

/// The hook's JSON reply, or `None` to leave the result as it is.
pub fn claude_post_tool_use(input: &str) -> Option<String> {
    let target = sqz_engine::claude_post_tool_use_target(input)?;
    let proxy = CliProxy::new().ok()?;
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
                    let compressed =
                        catch_panic(|| proxy.intercept_output_with_options(&target.label, &text, opts)).ok()?;
                    if text.len().saturating_sub(compressed.len()) / 4 >= MIN_SAVING_TOKENS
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
    use serde_json::json;

    #[test]
    fn read_write_back_touches_only_file_content() {
        let mut response = json!({
            "type": "text",
            "file": {
                "filePath": "/tmp/a.txt",
                "content": "original",
                "numLines": 12,
                "startLine": 1,
                "totalLines": 40
            }
        })
        .as_object()
        .unwrap()
        .clone();
        assert!(write_back_read(&mut response, "squeezed".to_string()));
        let file = response["file"].as_object().unwrap();
        assert_eq!(file["content"], "squeezed");
        assert_eq!(file["filePath"], "/tmp/a.txt");
        assert_eq!(file["numLines"], 12);
        assert_eq!(file["startLine"], 1);
        assert_eq!(file["totalLines"], 40);
        assert_eq!(response["type"], "text");
        assert_eq!(file.len(), 5);
    }

    #[test]
    fn read_write_back_needs_a_file_object() {
        let mut response = json!({ "type": "text" }).as_object().unwrap().clone();
        assert!(!write_back_read(&mut response, "squeezed".to_string()));
        assert_eq!(response.len(), 1);
        assert_eq!(response["type"], "text");
    }
}
