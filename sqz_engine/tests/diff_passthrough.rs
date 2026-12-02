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

/// The same two-file `gh pr diff` payload the quality bench measures, so the
/// engine test and the benchmark agree on what a real hunk looks like.
fn pr_diff() -> String {
    let mut out = String::new();
    for f in ["src/billing/refund.py", "src/billing/ledger.py"] {
        out.push_str(&format!(
            "diff --git a/{f} b/{f}\n\
             index 3f2a1b9..8c7d6e5 100644\n\
             --- a/{f}\n\
             +++ b/{f}\n\
             @@ -10,14 +10,15 @@ class RefundService:\n"
        ));
        for i in 0..6 {
            out.push_str(&format!("     context_line_{i}()\n"));
        }
        out.push_str(
            "-    if amount_cents <= 0:\n\
             +    if amount_cents <= 0 or amount_cents > charge.amount_cents:\n\
             +        log.warning(\"refund over charge\")\n",
        );
        for i in 6..12 {
            out.push_str(&format!("     context_line_{i}()\n"));
        }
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
    let (engine, _dir) = engine();
    let input = pr_diff();
    let result = engine
        .compress_with_mode(&input, CompressionMode::Default)
        .expect("compress should succeed");

    assert!(
        result.stages_applied.iter().any(|s| s == "diff_payload"),
        "the diff must be tagged: {:?}",
        result.stages_applied
    );
    // Every changed line, verbatim, `+`/`-` prefix included.
    for line in input.lines().filter(|l| {
        (l.starts_with('+') || l.starts_with('-'))
            && !l.starts_with("+++ ")
            && !l.starts_with("--- ")
    }) {
        assert!(result.data.contains(line), "changed line dropped: {line:?}");
    }
    assert!(
        result.data.contains("-    if amount_cents <= 0:"),
        "the removed line must stay: {}",
        result.data
    );
    for marker in ["«", "§ref", "segments omitted"] {
        assert!(!result.data.contains(marker), "found {marker} in output");
    }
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

#[test]
fn a_combined_diff_is_tagged_as_a_diff() {
    let (engine, _dir) = engine();

    // A realistic `git diff --cc` payload: two parents, so every hunk header
    // carries three ranges and changed lines are prefixed with two columns.
    let input = r#"diff --cc src/merge.rs
index 1a2b3c4,5d6e7f8..9a0b1c2 100644
--- a/src/merge.rs
+++ b/src/merge.rs
@@@ -10,7 -10,7 +10,9 @@@ fn merge(a: i32, b: i32) -> i32 {
  let total = 0;
-  let x = 5;
 - let y = 6;
++  let scaled = a * b;
++  let offset = scaled + 1;
  println!("Result: {}", total);
  println!("Result: {}", total + 1);
  println!("Result: {}", total + 2);
  println!("Result: {}", total + 3);
@@@ -20,5 -20,5 +25,7 @@@ fn split(a: i32) -> (i32, i32) {
  let left = a / 2;
-  let right = a % 2;
 - let rest = a - left;
++  let rem = a % 2;
++  let half = a / 2;
  println!("left: {}", left);
  println!("right: {}", right);
@@@ -30,3 -30,3 +38,5 @@@ fn finish() -> i32 {
  let base = 40;
-  return base + 2;
 - return base - 1;
++  let bump = 2;
++  return base + bump;
  // end of file
  // trailing note
  // trailing note two
"#;
    assert!(input.len() > 400, "fixture must be a realistic size");

    let result = engine
        .compress_with_mode(input, CompressionMode::Default)
        .expect("compress should succeed");

    assert!(
        result.stages_applied.iter().any(|s| s == "diff_payload"),
        "a combined diff must be tagged: {:?}",
        result.stages_applied
    );

    // Every change line should survive verbatim in the output
    for line in input.lines().filter(|l| l.starts_with('+') || l.starts_with('-')) {
        assert!(result.data.contains(line), "changed line dropped: {:?}", line);
    }
}