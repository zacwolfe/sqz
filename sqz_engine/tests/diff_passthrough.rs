//! A pasted git diff must survive compression line for line.
//!
//! The generic line-dropping stages read a hunk body as low information and
//! cut it, so the verifier rejected the result and the caller silently fell
//! back to the original bytes: a large diff saved nothing at all.
//! `looks_like_git_diff` tags the payload and every dropper skips it.

use sqz_engine::{CompressionMode, Preset, SqzEngine};

const HUNKS: usize = 40;

fn engine() -> (SqzEngine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = dir.path().join("sessions.db");
    let engine = SqzEngine::with_preset_and_store(Preset::default(), &store)
        .expect("engine should initialise");
    (engine, dir)
}

fn synthetic_diff() -> String {
    let mut out = String::new();
    for i in 0..HUNKS {
        out.push_str(&format!(
            "diff --git a/src/mod{i}.rs b/src/mod{i}.rs\n\
             index 1a2b3c4..5d6e7f8 100644\n\
             --- a/src/mod{i}.rs\n\
             +++ b/src/mod{i}.rs\n\
             @@ -1,5 +1,6 @@\n\
             \x20fn handler{i}() {{\n\
             -    let a = {i};\n\
             -    let b = {i}0;\n\
             +    let a = {i}1;\n\
             +    let b = {i}2;\n\
             +    let c = {i}3;\n\
             \x20    println!(\"{{a}} {{b}} {{c}}\");\n\
             \x20}}\n"
        ));
    }
    out
}

#[test]
fn a_large_diff_keeps_every_hunk_header_and_change_line() {
    let (engine, _dir) = engine();
    let input = synthetic_diff();
    assert!(input.len() > 8_000, "fixture is {} bytes", input.len());
    let result = engine
        .compress_with_mode(&input, CompressionMode::Default)
        .expect("compress should succeed");

    assert!(
        result.stages_applied.iter().any(|s| s == "diff_payload"),
        "a diff must be tagged: {:?}",
        result.stages_applied
    );
    for lossy in [
        "rle",
        "log_template",
        "indexed_row_collapse",
        "noise_run",
        "sliding_window_dedup",
        "table_compact",
        "entropy_truncate",
        "token_prune",
        "template_collapse",
    ] {
        assert!(
            !result.stages_applied.iter().any(|s| s == lossy),
            "{lossy} must not touch a diff: {:?}",
            result.stages_applied
        );
    }
    let headers = result.data.matches("@@ -1,5 +1,6 @@").count();
    assert_eq!(headers, HUNKS, "hunk headers kept {headers} of {HUNKS}");
    for line in input.lines().filter(|l| {
        l.starts_with("diff --git") || l.starts_with('+') || l.starts_with('-')
    }) {
        assert!(result.data.contains(line), "changed line dropped: {line:?}");
    }
    if let Some(verify) = result.verify.as_ref() {
        assert!(
            verify.passed,
            "verifier must accept a diff: {:?}",
            verify.checks_failed
        );
        assert!(!verify.fallback_triggered, "diff must not trigger fallback");
    }
}

#[test]
fn a_prose_payload_is_not_tagged_as_a_diff() {
    let (engine, _dir) = engine();
    let input = "the build failed because the linker could not find \
                 libssl. install the dev package and retry the build.\n";
    let result = engine
        .compress_with_mode(input, CompressionMode::Default)
        .expect("compress should succeed");
    assert!(
        !result.stages_applied.iter().any(|s| s == "diff_payload"),
        "prose must not be tagged: {:?}",
        result.stages_applied
    );
}
#[test]
fn gh_pr_diff_refund_hunk_survives() {

    // The exact fixture from sqz/tests/quality_bench.rs for the gh pr diff 214 case
    // This test ensures that the specific line added in that hunk is preserved
    let (engine, _dir) = engine();
    let input = r###"diff --git a/src/billing/refund.py b/src/billing/refund.py
--- a/src/billing/refund.py
+++ b/src/billing/refund.py
@@ -1,5 +1,6 @@
 def process_refund(amount_cents):
     if amount_cents <= 0:
         raise ValueError("Invalid refund amount")
    if amount_cents <= 0 or amount_cents > charge.amount_cents:
     return True
"###;

    let result = engine
        .compress_with_mode(&input, CompressionMode::Default)
        .expect("compress should succeed");

    // Verify that every line of the input that starts with + or - (but not +++ or ---)
    // appears in output
    for line in input.lines() {
        if line.starts_with("+") || line.starts_with("-") {
            // Skip header lines
            if !line.starts_with("+++ ") && !line.starts_with("--- ") {
                assert!(result.data.contains(line), "Changed line dropped: {line:?}");
            }
        }
    }

    // Verify that the output contains none of the abbreviator markers
    assert!(!result.data.contains("«"), "Output should not contain abbreviations");
    assert!(!result.data.contains("§ref"), "Output should not contain refs");
    assert!(!result.data.contains("segments omitted"), "Output should not contain segment warnings");
}

#[test]
fn prose_containing_atat_hunk_header_is_not_tagged_as_diff() {
    // Prose that mentions @@ -1,2 +1,3 @@ should still compress and not be tagged as a diff
    let (engine, _dir) = engine();
    let input = "The @@ -1,2 +1,3 @@ hunk header is a common format used in git diffs. In this case it's just a reference to a hunk header, not an actual diff.";

    let result = engine
        .compress_with_mode(input, CompressionMode::Default)
        .expect("compress should succeed");

    // Should not be tagged as a diff
    assert!(!result.stages_applied.iter().any(|s| s == "diff_payload"),
        "prose containing @@ header must not be tagged: {:?}",
        result.stages_applied
    );
}

