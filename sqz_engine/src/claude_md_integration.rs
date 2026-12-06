//! Claude Code `CLAUDE.md` prompt-level guidance installer.
//!
//! The PreToolUse hook (`.claude/settings.local.json`) only intercepts
//! `Bash`-tool commands. Claude Code's built-in `Read`/`Grep`/`Glob`
//! tools bypass shell hooks entirely — confirmed in
//! github.com/anthropics/claude-code/issues/4544. That means a heavy
//! session (file reads, searches, directory listings) can pass through
//! Claude Code without sqz ever seeing a single byte.
//!
//! Reported in issue #12 by @JCKodel:
//!
//! > Running claude on a long session don't show anything in the
//! > dashboard […] In practice, both Cursor and claude cli shows 0.
//!
//! This module installs prompt-level guidance into the project's
//! `CLAUDE.md` file. Claude Code reads `CLAUDE.md` at session start,
//! so the agent sees the instructions on every turn.
//!
//! The guidance block is kept small (at or under 1000 bytes including
//! the sentinels) because every session that loads `CLAUDE.md` pays for
//! it:
//!   * states the hook contract: Bash and Read are hooked automatically,
//!     and which commands are never rewritten;
//!   * explains every compression marker (`§ref:HASH§`,
//!     `[N ... omitted]`, `[xN frames]`, `«A1»`);
//!   * lists the recovery commands (`expand`, `SQZ_NO_DEDUP`,
//!     `SQZ_NO_ABBREV`).
//!
//! It does not recommend the `sqz-mcp` tools: that is not part of the
//! hook contract, and the block is the largest fixed per-session cost.
//!
//! Same install/uninstall semantics as
//! `codex_integration::install_agents_md_guidance`:
//!   * If `CLAUDE.md` doesn't exist → create it with sqz's block.
//!   * If it exists without the sqz block → append with a blank-line
//!     separator.
//!   * If it exists with an outdated sqz block → replace the block in
//!     place; with the current one → no-op (idempotent).
//!
//! The block is wrapped in HTML comment sentinels so `uninstall` can
//! excise it byte-exact.

use std::path::{Path, PathBuf};

use crate::error::{Result, SqzError};
use crate::kiro_integration::SteeringState;

// ── Sentinels (must match `remove_claude_md_guidance` byte-exact) ────────

const CLAUDE_MD_BEGIN: &str =
    "<!-- BEGIN sqz-claude-guidance (auto-installed by sqz init; remove this block to disable) -->";
const CLAUDE_MD_END: &str = "<!-- END sqz-claude-guidance -->";

/// Compute the path where `CLAUDE.md` lives for the given project.
///
/// Claude Code reads `CLAUDE.md` from the project root (not from
/// `.claude/`). This matches Anthropic's documented convention
/// (docs.anthropic.com/en/docs/claude-code/memory).
pub fn claude_md_path(project_dir: &Path) -> PathBuf {
    project_dir.join("CLAUDE.md")
}

/// Both places a project can keep `CLAUDE.md`: the root file Claude Code
/// reads, and the `.claude/` twin some teams commit instead.
pub fn claude_md_paths(project_dir: &Path) -> [PathBuf; 2] {
    [
        claude_md_path(project_dir),
        project_dir.join(".claude").join("CLAUDE.md"),
    ]
}

/// Compute the path of the user-level `~/.claude.json` config.
///
/// This is where Claude Code stores its `mcpServers` map. Registering
/// sqz-mcp here makes it available to every Claude Code session on
/// this machine. Matches what @JCKodel had to configure manually in
/// issue #12 — sqz init should do this for them.
///
/// Returns `None` if the home directory cannot be resolved (very
/// unusual — typically only in sandboxes or broken environments).
pub fn claude_user_json_path() -> Option<PathBuf> {
    // Honour $HOME (standard on Unix, set explicitly on Windows when
    // Claude Code is installed in the user-scope convention).
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(PathBuf::from(home).join(".claude.json"))
}

/// Build the markdown block that sqz appends to `CLAUDE.md`.
///
/// `sqz_path` is the absolute path of the sqz binary; we use it
/// verbatim in the recovery commands so Windows backslash paths render
/// correctly and the user can copy-paste them unchanged.
///
/// The block stays at or under 1000 bytes including the sentinels:
/// every session that loads `CLAUDE.md` pays for it, so it carries only
/// the hook contract, the marker legend, and the recovery commands.
pub fn claude_md_guidance_block(sqz_path: &str) -> String {
    format!(
        "\
{begin}

## sqz: tool output compression

sqz compresses tool output and hooks Bash and Read automatically.
PreToolUse pipes each command through `sqz compress` (`set -o pipefail`);
PostToolUse compresses output when a command was left as written.
Background jobs, followers/servers, REPLs, and anything already sqz'd
are never rewritten.

Markers:
- `§ref:HASH§`: repeat of content already delivered; `§ref:HASH:L40-80§`
  means lines 40-80 of it.
- `[N ... omitted]` / `[xN frames]`: skipped or repeated content.
- `«A1»`: a repeated phrase was abbreviated; first occurrence kept.

Recovery:
- Shell: `{sqz_path} expand a1b2c3d4` (hash or token).
- `SQZ_NO_DEDUP=1` before `sqz compress` for uncompressed output.
- `SQZ_NO_ABBREV=1` or `--no-abbrev` disables abbreviation.

Use the built-in Write/Edit tools; sqz has no write tools.

{end}
",
        begin = CLAUDE_MD_BEGIN,
        end = CLAUDE_MD_END,
    )
}

/// Return `true` if the given `CLAUDE.md` content already contains sqz's
/// guidance block (matched by the BEGIN sentinel).
fn claude_md_has_sqz_block(content: &str) -> bool {
    content.contains(CLAUDE_MD_BEGIN)
}

/// Bytes of the sqz block in the `CLAUDE.md` at `path`, markers included.
///
/// This is the text Claude Code loads into every request from that file.
pub fn claude_md_file_block_bytes(path: &Path) -> Option<usize> {
    let content = std::fs::read_to_string(path).ok()?;
    let (start, end) = claude_md_block_range(&content)?;
    Some(end - start)
}

/// Bytes of the sqz block in the project's `CLAUDE.md`, markers included.
pub fn claude_md_block_bytes(project_dir: &Path) -> Option<usize> {
    claude_md_file_block_bytes(&claude_md_path(project_dir))
}

/// Whether `sqz init` would replace the sqz block in `CLAUDE.md` for `sqz_path`.
pub fn claude_md_block_outdated(project_dir: &Path, sqz_path: &str) -> bool {
    std::fs::read_to_string(claude_md_path(project_dir)).is_ok_and(|content| {
        claude_md_block_range(&content).is_some_and(|(start, end)| {
            content[start..end].replace("\r\n", "\n") != claude_md_guidance_block(sqz_path).trim_end_matches('\n')
        })
    })
}

/// Whether the project's `CLAUDE.md` holds a sqz block uninstall can remove.
pub fn claude_md_has_guidance(project_dir: &Path) -> bool {
    std::fs::read_to_string(claude_md_path(project_dir))
        .is_ok_and(|s| claude_md_block_range(&s).is_some())
}

/// The byte range of the sqz block in `CLAUDE.md` content, END marker included.
fn claude_md_block_range(content: &str) -> Option<(usize, usize)> {
    let start = content.find(CLAUDE_MD_BEGIN)?;
    let end = start + content[start..].find(CLAUDE_MD_END)? + CLAUDE_MD_END.len();
    Some((start, end))
}

/// The sqz binary a block was written for, read back from its `expand` example.
fn claude_md_block_sqz_path(block: &str) -> Option<&str> {
    block.lines().find_map(|line| {
        line.strip_prefix("- Shell: `")?
            .split_once(" expand a1b2c3d4`")
            .map(|(path, _)| path)
    })
}

/// Compare the `CLAUDE.md` block against what this version writes for the same binary.
pub fn claude_md_file_state(path: &Path) -> SteeringState {
    let Ok(content) = std::fs::read_to_string(path) else {
        return SteeringState::Missing;
    };
    let Some((start, end)) = claude_md_block_range(&content) else {
        return SteeringState::UserAuthored;
    };
    let block = &content[start..end];
    match claude_md_block_sqz_path(block) {
        Some(p) if block.replace("\r\n", "\n") == claude_md_guidance_block(p).trim_end_matches('\n') => {
            SteeringState::Current
        }
        _ => SteeringState::Stale,
    }
}

/// The sqz binary path recorded in the file's block, if it has one.
///
/// Doctor prices a stale file against the block *that file's* binary
/// would get, so it needs the path read back out before choosing the
/// fallback.
pub fn claude_md_file_sqz_path(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let (start, end) = claude_md_block_range(&content)?;
    claude_md_block_sqz_path(&content[start..end]).map(str::to_string)
}

/// Compare the `CLAUDE.md` block against what this version writes for the same binary.
pub fn claude_md_guidance_state(project_dir: &Path) -> SteeringState {
    claude_md_file_state(&claude_md_path(project_dir))
}

/// Rewrite a stale `CLAUDE.md` block in place, keeping its sqz binary while that resolves.
pub fn refresh_claude_md_file(path: &Path, fallback_sqz_path: &str) -> Result<bool> {
    if claude_md_file_state(path) != SteeringState::Stale {
        return Ok(false);
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| SqzError::Other(format!("failed to read {}: {e}", path.display())))?;
    let sqz_path = claude_md_block_range(&content)
        .and_then(|(start, end)| claude_md_block_sqz_path(&content[start..end]))
        .filter(|p| crate::tool_hooks::resolve_sqz_binary(p).is_some())
        .unwrap_or(fallback_sqz_path)
        .to_string();
    write_claude_md_block(path, &content, &sqz_path)
}

/// Rewrite a stale `CLAUDE.md` block in place, keeping its sqz binary while that resolves.
pub fn refresh_claude_md_guidance(project_dir: &Path, fallback_sqz_path: &str) -> Result<bool> {
    refresh_claude_md_file(&claude_md_path(project_dir), fallback_sqz_path)
}

/// Swap the sqz block in `content` for this version's; the text around it keeps its bytes.
fn write_claude_md_block(path: &Path, content: &str, sqz_path: &str) -> Result<bool> {
    let Some((start, end)) = claude_md_block_range(content) else {
        return Ok(false);
    };
    let block = claude_md_guidance_block(sqz_path);
    if content[start..end].replace("\r\n", "\n") == block.trim_end_matches('\n') {
        return Ok(false);
    }
    let updated = format!("{}{}{}", &content[..start], block.trim_end_matches('\n'), &content[end..]);
    std::fs::write(path, updated)
        .map_err(|e| SqzError::Other(format!("failed to write {}: {e}", path.display())))?;
    Ok(true)
}

/// Install sqz's guidance block into `CLAUDE.md` at `project_dir`.
///
/// If `CLAUDE.md` doesn't exist yet, create it with a minimal preamble
/// and sqz's block. If it exists, append sqz's block (separated by a
/// blank line so it renders as a new markdown section). If the block
/// is already present (detected by the BEGIN sentinel), it is replaced
/// in place when it differs from this version's block for `sqz_path`,
/// and the file is left alone otherwise, so `sqz init` stays idempotent.
///
/// Returns `true` when the file was created or modified, `false` when
/// sqz's current block was already present.
pub fn install_claude_md_guidance(project_dir: &Path, sqz_path: &str) -> Result<bool> {
    let path = claude_md_path(project_dir);
    let block = claude_md_guidance_block(sqz_path);

    if path.exists() {
        let existing = std::fs::read_to_string(&path).map_err(|e| {
            SqzError::Other(format!("failed to read {}: {e}", path.display()))
        })?;
        if claude_md_has_sqz_block(&existing) {
            return write_claude_md_block(&path, &existing, sqz_path);
        }
        // Append with a guaranteed blank-line separator so sqz's
        // section doesn't accidentally fuse with a trailing user
        // section.
        let mut new_content = existing;
        if !new_content.ends_with('\n') {
            new_content.push('\n');
        }
        if !new_content.ends_with("\n\n") {
            new_content.push('\n');
        }
        new_content.push_str(&block);
        std::fs::write(&path, new_content).map_err(|e| {
            SqzError::Other(format!("failed to write {}: {e}", path.display()))
        })?;
        return Ok(true);
    }

    // Fresh CLAUDE.md — add a tiny preamble so the file is
    // self-explanatory to users who encounter it for the first time.
    let mut content = String::from(
        "# CLAUDE.md\n\
         \n\
         Project-level instructions for [Claude Code](https://docs.anthropic.com/en/docs/claude-code).\n\
         \n",
    );
    content.push_str(&block);
    std::fs::write(&path, content).map_err(|e| {
        SqzError::Other(format!("failed to write {}: {e}", path.display()))
    })?;
    Ok(true)
}

/// Remove sqz's guidance block from `CLAUDE.md` if present.
///
/// Locates the block by its BEGIN/END sentinels and excises the
/// entire range including one preceding blank line (if any) so the
/// remaining file reads cleanly. If `CLAUDE.md` becomes empty (or
/// contains only the sqz preamble) after removal, deletes the file.
///
/// Returns the path plus a flag indicating whether anything changed.
/// Missing file or missing block → `(path, false)`.
pub fn remove_claude_md_guidance(
    project_dir: &Path,
) -> Result<Option<(PathBuf, bool)>> {
    let path = claude_md_path(project_dir);
    if !path.exists() {
        return Ok(None);
    }

    let content = std::fs::read_to_string(&path).map_err(|e| {
        SqzError::Other(format!("failed to read {}: {e}", path.display()))
    })?;

    let begin_idx = match content.find(CLAUDE_MD_BEGIN) {
        Some(i) => i,
        None => return Ok(Some((path, false))),
    };
    let after_end_idx = match content[begin_idx..].find(CLAUDE_MD_END) {
        Some(i) => begin_idx + i + CLAUDE_MD_END.len(),
        None => {
            // BEGIN without END — file was edited by hand. Leave it
            // alone rather than risk mutilating user content.
            return Ok(Some((path, false)));
        }
    };

    // Same cut as the AGENTS.md block: the separator install added goes too.
    let new_content = crate::codex_integration::excise_range(&content, begin_idx, after_end_idx);

    // If nothing meaningful remains (just our preamble or whitespace),
    // delete the file — don't leave an empty marker behind.
    let remaining_trimmed = new_content.trim();
    let is_only_preamble = remaining_trimmed
        == "# CLAUDE.md\n\n\
            Project-level instructions for [Claude Code](https://docs.anthropic.com/en/docs/claude-code)."
            .trim()
        || remaining_trimmed.is_empty();

    if is_only_preamble {
        std::fs::remove_file(&path).map_err(|e| {
            SqzError::Other(format!("failed to delete {}: {e}", path.display()))
        })?;
    } else {
        std::fs::write(&path, new_content).map_err(|e| {
            SqzError::Other(format!("failed to write {}: {e}", path.display()))
        })?;
    }

    Ok(Some((path, true)))
}

// ── MCP server registration in ~/.claude.json ────────────────────────────
//
// Claude Code reads its `mcpServers` map from `~/.claude.json`. Adding
// sqz-mcp here makes all three new tools (`sqz_read_file`, `sqz_grep`,
// `sqz_list_dir`) plus `compress`/`passthrough`/`expand` available in
// every Claude Code session on this machine.
//
// Reported in issue #12: @JCKodel had to add this entry by hand. `sqz
// init` should do it automatically so the average user doesn't have to
// know the config path or the exact JSON shape.

/// JSON sentinel we stamp into our `mcpServers.sqz` entry so we can
/// distinguish sqz-installed entries from user-edited ones on upgrade
/// or uninstall.
const SQZ_MCP_SENTINEL_KEY: &str = "_sqz_managed";

/// Register sqz-mcp as an MCP server in `~/.claude.json`.
///
/// Idempotent: if an `sqz` entry already exists and points at
/// `sqz-mcp --transport stdio`, we leave it alone and return
/// `Ok(false)`. If the entry exists but diverges (user edited the
/// command args), we also leave it alone — the user's customisation
/// wins. Only fresh installs write a new entry.
///
/// Returns:
///   * `Ok(true)` when a new entry was added.
///   * `Ok(false)` when an entry already existed (either sqz-managed
///     or user-customised).
///   * `Err(_)` on JSON parse error or write failure.
pub fn install_claude_mcp_config() -> Result<bool> {
    install_claude_mcp_config_at(None)
}

/// Internal: accept a home-dir override so tests can point at a tempdir
/// without touching `env::set_var("HOME")` — that mutates process-wide
/// state and races with parallel tests that also read HOME (e.g. the
/// api_proxy property tests that open `~/.sqz/sessions.db`).
pub(crate) fn install_claude_mcp_config_at(home_override: Option<&Path>) -> Result<bool> {
    let path = match home_override {
        Some(h) => h.join(".claude.json"),
        None => claude_user_json_path().ok_or_else(|| {
            SqzError::Other(
                "cannot resolve $HOME — ~/.claude.json location unknown".to_string(),
            )
        })?,
    };

    // Parent directory for new installs. On most systems $HOME already
    // exists; this is a safety net for sandboxed test environments.
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let text = if path.exists() {
        std::fs::read_to_string(&path).map_err(|e| {
            SqzError::Other(format!("failed to read {}: {e}", path.display()))
        })?
    } else {
        String::new()
    };
    let mut root: serde_json::Value = if text.trim().is_empty() {
        serde_json::json!({})
    } else {
        serde_json::from_str(&text).map_err(|e| {
            SqzError::Other(format!(
                "~/.claude.json exists but is not valid JSON: {e}"
            ))
        })?
    };

    // Ensure root is an object (Claude Code's config is always an
    // object; anything else is user corruption we shouldn't rewrite).
    let root_obj = root
        .as_object_mut()
        .ok_or_else(|| SqzError::Other(
            "~/.claude.json root must be a JSON object".to_string(),
        ))?;

    // Ensure mcpServers is an object.
    let mcp = root_obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| serde_json::json!({}));
    if !mcp.is_object() {
        *mcp = serde_json::json!({});
    }
    let mcp_obj = mcp
        .as_object_mut()
        .expect("just ensured mcp is an object");

    // Already present? Don't overwrite — the user may have customised
    // the command or args. Respect that by leaving the entry alone
    // regardless of whether it matches our defaults.
    if mcp_obj.contains_key("sqz") {
        return Ok(false);
    }

    mcp_obj.insert(
        "sqz".to_string(),
        serde_json::json!({
            "command": "sqz-mcp",
            "args": ["--transport", "stdio"],
            SQZ_MCP_SENTINEL_KEY: true
        }),
    );

    // Write back with a two-space indent (matches Claude Code's own
    // formatting so diffs stay clean).
    let mut out = serde_json::to_string_pretty(&root).map_err(|e| {
        SqzError::Other(format!("failed to serialize ~/.claude.json: {e}"))
    })?;
    if text.ends_with('\n') {
        out.push('\n');
    }
    std::fs::write(&path, out).map_err(|e| {
        SqzError::Other(format!("failed to write {}: {e}", path.display()))
    })?;
    Ok(true)
}

/// Remove sqz's `mcpServers.sqz` entry from `~/.claude.json` if we
/// installed it (detected by the `_sqz_managed` sentinel). Leaves
/// user-customised entries alone.
///
/// Returns `Ok(Some((path, true)))` when the entry was removed,
/// `Ok(Some((path, false)))` when present but not managed by sqz,
/// `Ok(None)` when the file doesn't exist, `Err(_)` on read/write
/// failure.
pub fn remove_claude_mcp_config() -> Result<Option<(PathBuf, bool)>> {
    remove_claude_mcp_config_at(None)
}

/// Whether `~/.claude.json` holds the `mcpServers.sqz` entry sqz installed.
pub fn claude_mcp_config_managed() -> bool {
    claude_user_json_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.pointer(&format!("/mcpServers/sqz/{SQZ_MCP_SENTINEL_KEY}"))?.as_bool())
        .unwrap_or(false)
}

/// Internal: home-dir-injectable counterpart used by tests. See
/// `install_claude_mcp_config_at` for rationale.
pub(crate) fn remove_claude_mcp_config_at(
    home_override: Option<&Path>,
) -> Result<Option<(PathBuf, bool)>> {
    let path = match home_override {
        Some(h) => h.join(".claude.json"),
        None => match claude_user_json_path() {
            Some(p) => p,
            None => return Ok(None),
        },
    };
    if !path.exists() {
        return Ok(None);
    }

    let text = std::fs::read_to_string(&path).map_err(|e| {
        SqzError::Other(format!("failed to read {}: {e}", path.display()))
    })?;
    let mut root: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            // Corrupted/non-JSON file — don't touch it.
            return Ok(Some((path, false)));
        }
    };

    let changed = {
        let Some(root_obj) = root.as_object_mut() else {
            return Ok(Some((path, false)));
        };
        let Some(mcp) = root_obj.get_mut("mcpServers").and_then(|v| v.as_object_mut())
        else {
            return Ok(Some((path, false)));
        };
        let is_managed = mcp
            .get("sqz")
            .and_then(|v| v.get(SQZ_MCP_SENTINEL_KEY))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if !is_managed {
            return Ok(Some((path, false)));
        }
        let removed = mcp.remove("sqz").is_some();
        if mcp.is_empty() {
            root_obj.remove("mcpServers");
        }
        removed
    };

    if changed {
        let mut out = serde_json::to_string_pretty(&root).map_err(|e| {
            SqzError::Other(format!("failed to serialize ~/.claude.json: {e}"))
        })?;
        if text.ends_with('\n') {
            out.push('\n');
        }
        std::fs::write(&path, out).map_err(|e| {
            SqzError::Other(format!("failed to write {}: {e}", path.display()))
        })?;
    }

    Ok(Some((path, changed)))
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn guidance_block_covers_hooks_markers_and_recovery() {
        let block = claude_md_guidance_block("/usr/local/bin/sqz");
        assert!(block.contains(CLAUDE_MD_BEGIN));
        assert!(block.contains(CLAUDE_MD_END));
        // The hook contract: Bash and Read are hooked automatically.
        assert!(block.contains("PreToolUse"));
        assert!(block.contains("PostToolUse"));
        assert!(block.contains("`sqz compress`"));
        assert!(block.contains("set -o pipefail"));
        assert!(block.contains("never rewritten"));
        // Every marker the compressor can emit must be explained.
        assert!(block.contains("§ref:HASH§"));
        assert!(block.contains("§ref:HASH:L40-80§"));
        assert!(block.contains("[N ... omitted]"));
        assert!(block.contains("[xN frames]"));
        assert!(block.contains("«A1»"));
        // Recovery paths.
        assert!(block.contains("/usr/local/bin/sqz expand a1b2c3d4"));
        assert!(block.contains("SQZ_NO_DEDUP"));
        assert!(block.contains("SQZ_NO_ABBREV"));
        assert!(block.contains("--no-abbrev"));
        // sqz has no write tools: point at the built-ins instead.
        assert!(block.contains("Write/Edit"));
        // The MCP preferred-tools recommendations are gone: they are not
        // part of the hook contract and cost tokens every session.
        assert!(!block.contains("sqz_read_file"));
        assert!(!block.contains("sqz_grep"));
        assert!(!block.contains("sqz_list_dir"));
    }

    #[test]
    fn guidance_block_fits_the_byte_budget() {
        let block = claude_md_guidance_block("/usr/local/bin/sqz");
        let len = block.len();
        assert!(len <= 1000, "guidance block is {len} bytes, budget is 1000");
        let mut lines = block.lines();
        assert_eq!(lines.next(), Some(CLAUDE_MD_BEGIN));
        assert_eq!(lines.next_back(), Some(CLAUDE_MD_END));
    }

    #[test]
    fn install_creates_new_claude_md() {
        let dir = TempDir::new().unwrap();
        let changed =
            install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        assert!(changed);
        let content = std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap();
        assert!(content.starts_with("# CLAUDE.md"));
        assert!(content.contains(CLAUDE_MD_BEGIN));
        assert!(content.contains(CLAUDE_MD_END));
    }

    #[test]
    fn install_appends_to_existing_claude_md() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        std::fs::write(
            &path,
            "# My project rules\n\n- Always use 2-space indent\n- Be polite\n",
        )
        .unwrap();

        let changed =
            install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        assert!(changed);

        let content = std::fs::read_to_string(&path).unwrap();
        // User's original content must survive unchanged.
        assert!(content.contains("My project rules"));
        assert!(content.contains("Be polite"));
        // sqz's block must come AFTER the user's content.
        let user_idx = content.find("Be polite").unwrap();
        let sqz_idx = content.find(CLAUDE_MD_BEGIN).unwrap();
        assert!(
            sqz_idx > user_idx,
            "sqz block must append after existing content, not prepend"
        );
    }

    #[test]
    fn install_is_idempotent() {
        let dir = TempDir::new().unwrap();
        install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        let second = install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz")
            .unwrap();
        assert!(!second, "second install must be a no-op");

        let content = std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap();
        let occurrences = content.matches(CLAUDE_MD_BEGIN).count();
        assert_eq!(
            occurrences, 1,
            "re-running sqz init must not duplicate the block"
        );
    }

    #[test]
    fn remove_returns_none_when_file_missing() {
        let dir = TempDir::new().unwrap();
        assert!(remove_claude_md_guidance(dir.path()).unwrap().is_none());
    }

    #[test]
    fn remove_excises_block_and_preserves_user_content() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        std::fs::write(
            &path,
            "# My project rules\n\n- Always use 2-space indent\n- Be polite\n",
        )
        .unwrap();

        install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        let (_returned_path, changed) =
            remove_claude_md_guidance(dir.path()).unwrap().unwrap();
        assert!(changed);

        let content = std::fs::read_to_string(&path).unwrap();
        assert!(!content.contains(CLAUDE_MD_BEGIN));
        assert!(!content.contains(CLAUDE_MD_END));
        assert!(
            content.contains("My project rules"),
            "user's rules must survive uninstall"
        );
        assert!(content.contains("Be polite"));
    }

    #[test]
    fn remove_gives_back_the_user_text_byte_for_byte() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let mine = "# My project rules\n\n- Always use 2-space indent\n- Be polite\n";
        std::fs::write(&path, mine).unwrap();
        install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        assert!(claude_md_has_guidance(dir.path()));
        remove_claude_md_guidance(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), mine);
        assert!(!claude_md_has_guidance(dir.path()));

        install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        let after = "\n## After sqz\n\nKeep commits small.\n";
        let mut content = std::fs::read_to_string(&path).unwrap();
        content.push_str(after);
        std::fs::write(&path, content).unwrap();
        remove_claude_md_guidance(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{mine}{after}"));
    }

    fn old_block(sqz: &str) -> String {
        format!(
            "{CLAUDE_MD_BEGIN}\n\n## sqz\n\n- Shell: `{sqz} expand a1b2c3d4` (or paste the whole token\n  `{sqz} expand §ref:a1b2c3d4§`).\n- To get uncompressed output for one command: prefix it with\n  `SQZ_NO_DEDUP=1` (e.g. `SQZ_NO_DEDUP=1 git log | sqz compress`).\n\n{CLAUDE_MD_END}"
        )
    }

    #[test]
    fn refresh_replaces_the_block_and_keeps_surrounding_bytes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let head = "# Team\n\nPrefer small diffs.\n\n";
        let tail = "\n\n## After\n\nKeep me.\n";
        std::fs::write(&path, format!("{head}{}{tail}", old_block("/gone/sqz"))).unwrap();

        assert!(refresh_claude_md_guidance(dir.path(), "/fallback/sqz").unwrap());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(
            content.starts_with(head),
            "text before the block must stay byte-identical"
        );
        assert!(
            content.ends_with(tail),
            "text after the block must stay byte-identical"
        );
        let block = claude_md_guidance_block("/fallback/sqz");
        assert_eq!(
            &content[head.len()..content.len() - tail.len()],
            block.trim_end_matches('\n')
        );
        assert_eq!(claude_md_guidance_state(dir.path()), SteeringState::Current);
    }

    #[test]
    fn an_old_block_is_stale_and_refreshed_in_place() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        let bin = dir.path().join("sqz");
        std::fs::write(&bin, "").unwrap();
        let bin = bin.to_string_lossy().to_string();
        let (head, tail) = ("# Team\n\nPrefer small diffs.\n\n", "\n\n## After\n\nKeep me.\n");
        std::fs::write(&path, format!("{head}{}{tail}", old_block(&bin))).unwrap();

        assert_eq!(claude_md_guidance_state(dir.path()), SteeringState::Stale);
        assert!(refresh_claude_md_guidance(dir.path(), "/fallback/sqz").unwrap());
        let block = claude_md_guidance_block(&bin);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{head}{}{tail}", block.trim_end_matches('\n'))
        );
        assert_eq!(claude_md_guidance_state(dir.path()), SteeringState::Current);
        assert!(!refresh_claude_md_guidance(dir.path(), "/fallback/sqz").unwrap());

        std::fs::write(&path, format!("{head}{}{tail}", old_block("/gone/sqz"))).unwrap();
        assert!(refresh_claude_md_guidance(dir.path(), "/fallback/sqz").unwrap());
        assert!(std::fs::read_to_string(&path).unwrap().contains("`/fallback/sqz expand a1b2c3d4`"));

        assert!(claude_md_block_outdated(dir.path(), "/other/sqz"));
        assert!(install_claude_md_guidance(dir.path(), "/other/sqz").unwrap());
        assert!(!claude_md_block_outdated(dir.path(), "/other/sqz"));
        assert!(!install_claude_md_guidance(dir.path(), "/other/sqz").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap().matches(CLAUDE_MD_BEGIN).count(), 1);

        std::fs::write(&path, "# Only mine\n").unwrap();
        assert_eq!(claude_md_guidance_state(dir.path()), SteeringState::UserAuthored);
        assert!(!refresh_claude_md_guidance(dir.path(), "/fallback/sqz").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Only mine\n");
    }

    #[test]
    fn remove_deletes_file_if_only_preamble_remains() {
        // Pure sqz install (no user content): uninstall should delete
        // the file rather than leave an empty preamble behind.
        let dir = TempDir::new().unwrap();
        install_claude_md_guidance(dir.path(), "/usr/local/bin/sqz").unwrap();
        let path = dir.path().join("CLAUDE.md");
        assert!(path.exists());

        remove_claude_md_guidance(dir.path()).unwrap();
        assert!(!path.exists(), "pure-sqz CLAUDE.md should be deleted on uninstall");
    }

    #[test]
    fn remove_is_noop_when_block_absent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("CLAUDE.md");
        std::fs::write(&path, "# User-only file\n").unwrap();

        let (_, changed) = remove_claude_md_guidance(dir.path()).unwrap().unwrap();
        assert!(!changed);

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "# User-only file\n", "file must be untouched");
    }

    // ── MCP registration tests ─────────────────────────────────────────
    //
    // These tests use the `_at` variants to inject a tempdir without
    // touching $HOME. The public functions read $HOME directly, but we
    // avoid that in tests because env::set_var is process-wide and
    // races with parallel tests that also read HOME (e.g. the api_proxy
    // property tests open `~/.sqz/sessions.db`).

    #[test]
    fn install_mcp_creates_new_config() {
        let dir = TempDir::new().unwrap();
        let changed = install_claude_mcp_config_at(Some(dir.path())).unwrap();
        assert!(changed);

        let path = dir.path().join(".claude.json");
        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json["mcpServers"]["sqz"]["command"], "sqz-mcp");
        assert_eq!(
            json["mcpServers"]["sqz"]["args"],
            serde_json::json!(["--transport", "stdio"])
        );
        // Sentinel so uninstall can distinguish sqz-managed from
        // user-edited entries.
        assert_eq!(json["mcpServers"]["sqz"][SQZ_MCP_SENTINEL_KEY], true);
    }

    #[test]
    fn install_mcp_preserves_existing_servers() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        let existing = serde_json::json!({
            "someOtherKey": "preserved",
            "mcpServers": {
                "dart-mcp-server": {
                    "command": "dart",
                    "args": ["mcp-server"],
                    "env": {}
                }
            }
        });
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();

        install_claude_mcp_config_at(Some(dir.path())).unwrap();

        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        // User's existing MCP server survives.
        assert_eq!(json["mcpServers"]["dart-mcp-server"]["command"], "dart");
        // sqz was added alongside it.
        assert_eq!(json["mcpServers"]["sqz"]["command"], "sqz-mcp");
        // Top-level keys unrelated to MCP also survive.
        assert_eq!(json["someOtherKey"], "preserved");
    }

    #[test]
    fn install_mcp_is_idempotent() {
        let dir = TempDir::new().unwrap();
        install_claude_mcp_config_at(Some(dir.path())).unwrap();
        let second = install_claude_mcp_config_at(Some(dir.path())).unwrap();
        assert!(!second, "second install must be a no-op");
    }

    #[test]
    fn install_mcp_preserves_user_customised_entry() {
        // If the user has already configured sqz with their own
        // command/args, we MUST NOT overwrite them. Respecting that
        // is the difference between a helpful install and one that
        // silently breaks user config.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        let user_config = serde_json::json!({
            "mcpServers": {
                "sqz": {
                    "command": "/custom/path/sqz-mcp",
                    "args": ["--verbose"],
                    "env": { "SQZ_PRESET": "aggressive" }
                }
            }
        });
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&user_config).unwrap(),
        )
        .unwrap();

        let changed = install_claude_mcp_config_at(Some(dir.path())).unwrap();
        assert!(!changed, "must not overwrite user-customised entry");

        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        // User's custom command survives.
        assert_eq!(
            json["mcpServers"]["sqz"]["command"],
            "/custom/path/sqz-mcp"
        );
        assert_eq!(
            json["mcpServers"]["sqz"]["args"],
            serde_json::json!(["--verbose"])
        );
    }

    #[test]
    fn remove_mcp_only_removes_sqz_managed_entry() {
        // Complement to the test above: uninstall must leave
        // user-customised entries alone too.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        let user_config = serde_json::json!({
            "mcpServers": {
                "sqz": {
                    "command": "/custom/path/sqz-mcp",
                    "args": ["--verbose"]
                }
            }
        });
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&user_config).unwrap(),
        )
        .unwrap();

        let (_, changed) =
            remove_claude_mcp_config_at(Some(dir.path())).unwrap().unwrap();
        assert!(!changed, "must not remove user-customised entry");

        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(
            json["mcpServers"]["sqz"]["command"],
            "/custom/path/sqz-mcp",
            "user's custom entry must survive uninstall"
        );
    }

    #[test]
    fn remove_mcp_removes_managed_entry_and_preserves_others() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        let existing = serde_json::json!({
            "mcpServers": {
                "dart-mcp-server": {
                    "command": "dart",
                    "args": ["mcp-server"]
                }
            }
        });
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&existing).unwrap(),
        )
        .unwrap();

        install_claude_mcp_config_at(Some(dir.path())).unwrap();
        let (_, changed) =
            remove_claude_mcp_config_at(Some(dir.path())).unwrap().unwrap();
        assert!(changed);

        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert!(
            json["mcpServers"].get("sqz").is_none(),
            "sqz entry must be removed"
        );
        assert_eq!(
            json["mcpServers"]["dart-mcp-server"]["command"], "dart",
            "other MCP servers must survive"
        );
    }

    #[test]
    fn install_mcp_handles_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(&path, "").unwrap();

        let changed = install_claude_mcp_config_at(Some(dir.path())).unwrap();
        assert!(changed);

        let content = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(json["mcpServers"]["sqz"]["command"], "sqz-mcp");
    }

    #[test]
    fn install_mcp_rejects_non_object_root() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(&path, r#"["not", "an", "object"]"#).unwrap();

        let result = install_claude_mcp_config_at(Some(dir.path()));
        assert!(result.is_err(), "array root must be rejected — corrupted config");
    }

    #[test]
    fn block_bytes_measures_only_the_sqz_block() {
        let dir = TempDir::new().unwrap();
        let content =
            format!("intro\n{CLAUDE_MD_BEGIN}\nbody\n{CLAUDE_MD_END}\noutro\n");
        std::fs::write(claude_md_path(dir.path()), &content).unwrap();
        let start = content.find(CLAUDE_MD_BEGIN).unwrap();
        let len = content[start..].find(CLAUDE_MD_END).unwrap()
            + CLAUDE_MD_END.len();
        assert_eq!(claude_md_block_bytes(dir.path()), Some(len));

        std::fs::write(claude_md_path(dir.path()), "no block\n").unwrap();
        assert_eq!(claude_md_block_bytes(dir.path()), None);
        assert_eq!(
            claude_md_block_bytes(&dir.path().join("missing")),
            None
        );
    }

    #[test]
    fn claude_md_paths_cover_the_root_file_and_the_claude_twin() {
        let dir = TempDir::new().unwrap();
        assert_eq!(
            claude_md_paths(dir.path()),
            [
                dir.path().join("CLAUDE.md"),
                dir.path().join(".claude").join("CLAUDE.md"),
            ]
        );
    }

    #[test]
    fn file_level_helpers_work_on_the_claude_twin() {
        let dir = TempDir::new().unwrap();
        let twin = dir.path().join(".claude").join("CLAUDE.md");
        std::fs::create_dir_all(twin.parent().unwrap()).unwrap();
        let (head, tail) = ("# Team\n\nPrefer small diffs.\n\n", "\n\n## After\n\nKeep me.\n");
        std::fs::write(&twin, format!("{head}{}{tail}", old_block("/gone/sqz"))).unwrap();

        assert_eq!(claude_md_file_state(&twin), SteeringState::Stale);
        let bytes = claude_md_file_block_bytes(&twin).unwrap();
        assert!(bytes > 0);
        assert!(refresh_claude_md_file(&twin, "/fallback/sqz").unwrap());
        let block = claude_md_guidance_block("/fallback/sqz");
        assert_eq!(
            std::fs::read_to_string(&twin).unwrap(),
            format!("{head}{}{tail}", block.trim_end_matches('\n'))
        );
        assert_eq!(claude_md_file_state(&twin), SteeringState::Current);
        assert!(!refresh_claude_md_file(&twin, "/fallback/sqz").unwrap());
    }

    #[test]
    fn file_sqz_path_reads_the_block_or_returns_none() {
        let dir = TempDir::new().unwrap();
        let twin = dir.path().join(".claude").join("CLAUDE.md");
        std::fs::create_dir_all(twin.parent().unwrap()).unwrap();

        // Block present: the binary it was written for comes back.
        std::fs::write(&twin, old_block("/old/bin/sqz")).unwrap();
        assert_eq!(claude_md_file_sqz_path(&twin).as_deref(), Some("/old/bin/sqz"));

        // No block at all: nothing to read back.
        std::fs::write(&twin, "# Only mine\n").unwrap();
        assert_eq!(claude_md_file_sqz_path(&twin), None);

        // Missing file: nothing to read back.
        assert_eq!(claude_md_file_sqz_path(&dir.path().join("missing")), None);
    }
}
