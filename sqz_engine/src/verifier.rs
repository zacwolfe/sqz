/// Two-pass compression verifier.
///
/// After compression, the verifier checks that critical information was
/// preserved. Any failed invariant signals the caller to fall back to a safer
/// (less aggressive) compression mode.
///
/// Checks performed:
/// 1. Required JSON keys present (if original was JSON)
/// 2. Numeric fields unchanged (no value corruption)
/// 3. Error/warning lines retained (critical signal preservation)
/// 4. Diff hunk headers present (if input was a git diff)
/// 5. File paths preserved (no path truncation)
/// 6. Minimum content retention (output not too short vs input)
/// 7. Identifier/path/URL preservation — deterministic token scan covering
///    filesystem paths, URLs, backtick-quoted code identifiers, environment
///    variable names, and version numbers. Added after the sessions that
///    produced the `packages → pkgs` / `configuration/` / `repository/` bug
///    class — the idea (post-compression preservation check) was prompted
///    by caveman-compress's validate.py, but the scan mechanism, inputs,
///    and integration point are sqz-specific.
///
/// Omission rule: content may be dropped only when the output declares it with
/// a count (`[N segments omitted]`, `[×N similar lines]`, `...+N more`). Under
/// a declaration, checks 3 and 7 require preservation only of lines that carry
/// diagnostic signal; without one they require everything.

use crate::text_search;
use crate::types::VerifyResult;

pub struct Verifier;

impl Verifier {
    /// Run all invariant checks on `original` → `compressed`.
    ///
    /// Returns a `VerifyResult` with confidence score and check details.
    /// If any check failed, `result.fallback_triggered` is set and the caller
    /// should re-compress with a safer preset.
    pub fn verify(original: &str, compressed: &str) -> VerifyResult {
        let mut passed = Vec::new();
        let mut failed = Vec::new();

        // Omission declaration. A reduction is allowed to drop content only
        // when the output says it did (`[110 low-information segments
        // omitted]`, `[... 4000 chars omitted ...]`, `[×119 similar lines]`).
        // That marker is the difference between a summary and a silent loss:
        // the reader knows the rest exists and can ask for it. When the marker
        // is present, the content checks are scoped to the lines that must
        // survive no matter what (`carries_signal`); when it is absent,
        // everything the input contained is still required.
        let declared_omission = declares_omission(original, compressed);
        // Declared template blocks are an invertible encoding: the block names
        // its row count, prints the row template once with `%` per variable
        // field, and lists each row's values in field order. Expanding them
        // before the content checks keeps every invariant strict (nothing may
        // be missing) while letting forty rows that share one message collapse
        // to that message plus their forty locations. A malformed block is left
        // unexpanded, so a buggy stage cannot use a bogus block to launder a
        // loss: the expansion has to reproduce the original strings or the
        // checks still fail.
        let expanded = crate::template_collapse::expand_declared_templates(compressed);
        let search = expanded.as_str();
        let must_survive: Vec<&str> = if declared_omission {
            original
                .lines()
                .filter(|line| carries_signal(line))
                .collect()
        } else {
            original.lines().collect()
        };

        // Check 1: Content retention (advisory): how much smaller the output is.
        let retention = if original.is_empty() {
            1.0
        } else {
            compressed.len() as f64 / original.len() as f64
        };
        if retention >= 0.10 {
            passed.push("min_retention".to_string());
        } else {
            failed.push((
                "min_retention".to_string(),
                format!("output is only {:.1}% of input length", retention * 100.0),
            ));
        }

        // Check 2: Error/warning lines retained
        let error_lines: Vec<&str> = original
            .lines()
            .filter(|l| {
                let lower = l.to_lowercase();
                lower.contains("error:") || lower.contains("warning:") || lower.contains("fatal:")
                    || lower.contains("panic:") || lower.contains("exception:")
            })
            .collect();
        if error_lines.is_empty() {
            passed.push("error_lines".to_string());
        } else {
            let trimmed: Vec<&str> = error_lines.iter().map(|l| l.trim()).collect();
            let missing = text_search::present(search, &trimmed)
                .iter()
                .filter(|&&p| !p)
                .count();
            if missing == 0 {
                passed.push("error_lines".to_string());
            } else {
                failed.push((
                    "error_lines".to_string(),
                    format!("{missing} error/warning line(s) missing from output"),
                ));
            }
        }

        // Check 3: File paths preserved (lines containing / or \ with extension)
        //
        // Scoped by `must_survive`: a declared omission may drop the path on a
        // plain data row (`tests/test_db.py::test_x PASSED`), never the path on
        // a failure or a `path:line` location — those are how the reader finds
        // the broken code.
        let path_lines: Vec<&str> = must_survive
            .iter()
            .copied()
            .filter(|l| {
                (l.contains('/') || l.contains('\\'))
                    && l.chars().any(|c| c == '.')
                    && l.len() < 200 // skip very long lines
            })
            .take(20) // only check first 20 path-like lines
            .collect();
        if path_lines.is_empty() {
            passed.push("file_paths".to_string());
        } else {
            let missing_paths = path_lines
                .iter()
                .filter(|&&line| {
                    // Extract the path-like token and check it's in the output
                    let token = line.split_whitespace()
                        .find(|t| t.contains('/') || t.contains('\\'))
                        .unwrap_or("");
                    !token.is_empty() && !search.contains(token)
                })
                .count();
            if missing_paths == 0 {
                passed.push("file_paths".to_string());
            } else {
                failed.push((
                    "file_paths".to_string(),
                    format!("{missing_paths} file path(s) missing from output"),
                ));
            }
        }

        // Check 4: JSON key preservation (if original is JSON)
        //
        // Only keys that carry a payload are required. Projection is allowed
        // to drop nulls, empty collections/strings, and bookkeeping ids
        // (`request_id`, `etag`, ...); counting those as losses made every
        // ordinary API payload fail the check the moment the threshold became
        // a hard gate. Retention is still measured as a 50% ratio so a
        // representation that legitimately merges nested keys (TOON tables)
        // is not rejected for being a different shape.
        let orig_trimmed = original.trim();
        if orig_trimmed.starts_with('{') || orig_trimmed.starts_with('[') {
            if let Ok(orig_val) = serde_json::from_str::<serde_json::Value>(orig_trimmed) {
                let orig_keys = required_top_level_keys(&orig_val);
                if orig_keys.is_empty() {
                    passed.push("json_keys".to_string());
                } else {
                    let present: usize = orig_keys
                        .iter()
                        .filter(|&&k| search.contains(k))
                        .count();
                    let retention_ratio = present as f64 / orig_keys.len() as f64;
                    // Pass if at least 50% of original keys are present
                    if retention_ratio >= 0.5 {
                        passed.push("json_keys".to_string());
                    } else {
                        let missing: Vec<&str> = orig_keys
                            .iter()
                            .filter(|&&k| !search.contains(k))
                            .copied()
                            .collect();
                        failed.push((
                            "json_keys".to_string(),
                            format!("only {:.0}% of JSON keys retained; missing: {:?}",
                                retention_ratio * 100.0,
                                &missing[..missing.len().min(5)]),
                        ));
                    }
                }
            } else {
                passed.push("json_keys".to_string()); // not valid JSON, skip
            }
        } else {
            passed.push("json_keys".to_string()); // not JSON, skip
        }

        // Check 5: Diff hunk headers preserved (if input is a git diff)
        let hunk_headers: Vec<&str> = original
            .lines()
            .filter(|l| l.starts_with("@@"))
            .collect();
        if hunk_headers.is_empty() {
            passed.push("diff_hunks".to_string());
        } else {
            let missing_hunks = text_search::present(search, &hunk_headers)
                .iter()
                .filter(|&&p| !p)
                .count();
            if missing_hunks == 0 {
                passed.push("diff_hunks".to_string());
            } else {
                failed.push((
                    "diff_hunks".to_string(),
                    format!("{missing_hunks} diff hunk header(s) missing"),
                ));
            }
        }

        // Check 6: Numeric values preserved (spot-check first 10 numbers)
        //
        // Two calibrations keep this from rejecting reductions it should
        // accept, without loosening the rule for content that survives:
        //
        // - Standalone literals only. Digits glued to letters or underscores
        //   (`req_7f3a9c21`, `filler-11`, `v1.2.3`) are identifier fragments;
        //   the preservation check already covers those identifiers.
        // - A number is only required when the line that carried it is still
        //   represented in the output. Formatters are supposed to drop noise
        //   lines such as a build timing (`... in 7.42s`) or a progress count
        //   (`running 300 tests`); demanding those numbers made every cargo
        //   test formatter trip the gate. When the line survived, its numbers
        //   must survive with it.
        let numbers = numbers_on_surviving_lines(original, search, declared_omission);
        if numbers.is_empty() {
            passed.push("numeric_values".to_string());
        } else {
            let missing_nums = numbers
                .iter()
                .filter(|&&n| !search.contains(n))
                .count();
            if missing_nums == 0 {
                passed.push("numeric_values".to_string());
            } else {
                failed.push((
                    "numeric_values".to_string(),
                    format!("{missing_nums} numeric value(s) missing from output"),
                ));
            }
        }

        // Check 7: Preservation tokens — identifier-shaped substrings the
        // model may dereference (paths, URLs, backticked code, env vars,
        // version numbers). See the session fixes for `packages/`,
        // `configuration/`, `repository/` — this check catches that bug
        // class deterministically rather than waiting for user reports.
        //
        // We require at least 85% of preservation tokens to survive. Lower
        // than 100% because: (1) dedup may have collapsed a repeated path
        // into a `§ref:…§` marker intentionally, and (2) the scanner is
        // heuristic and may flag a token that the pipeline legitimately
        // rewrote (e.g. long base64 truncated by entropy_truncate).
        //
        // Scoped the same way as `file_paths`: under a declared omission the
        // scan covers the surviving signal lines, because the omitted block is
        // explicitly accounted for by its marker and identifier factsheet.
        let preservation_source: String = if declared_omission {
            must_survive.join("\n")
        } else {
            original.to_string()
        };
        let preservation_tokens = extract_preservation_tokens(&preservation_source);
        if preservation_tokens.is_empty() {
            passed.push("preservation".to_string());
        } else {
            let tokens: Vec<&str> = preservation_tokens.iter().map(String::as_str).collect();
            let hits = text_search::present(search, &tokens);
            let present = hits.iter().filter(|&&p| p).count();
            let total = preservation_tokens.len();
            let ratio = present as f64 / total as f64;
            if ratio >= 0.85 {
                passed.push("preservation".to_string());
            } else {
                let missing: Vec<&str> = tokens
                    .iter()
                    .zip(&hits)
                    .filter(|(_, &p)| !p)
                    .take(5)
                    .map(|(&t, _)| t)
                    .collect();
                failed.push((
                    "preservation".to_string(),
                    format!(
                        "only {}/{} preservation tokens retained ({:.0}%); missing: {:?}",
                        present, total, ratio * 100.0, missing,
                    ),
                ));
            }
        }

        // Check 8: Frame content — every frame a carriage-return collapse
        // dropped has to be progress display, never a content row.
        //
        // The collapse keeps the frames ahead of the trailing run plus the
        // final frame; everything in between is gone for good. That is only
        // safe when the dropped frames are redraws (`is_progress_frame`). A
        // row carrying real content has to stop the walk, so a content row
        // among the dropped frames means the marker is lying about what it
        // removed. A frame counts as retained only as a whole line, on its
        // own or as the residue before a `[xN frames]` marker; a substring
        // hit would let a content row hide inside a longer line the collapse
        // never emitted. Non-advisory: a bad marker must send the caller
        // back to lossless rather than ship.
        let cr_lines: Vec<&str> = original
            .lines()
            .filter(|line| line.contains('\r'))
            .collect();
        if !cr_lines.is_empty() && carries_frame_marker(compressed) {
            let kept_lines: Vec<&str> =
                compressed.lines().map(|line| line.trim_end()).collect();
            let mut dropped: Vec<&str> = Vec::new();
            for line in &cr_lines {
                for frame in line.split('\r').map(|frame| frame.trim_end()) {
                    if frame.trim().is_empty() {
                        continue;
                    }
                    if frame_kept(frame, &kept_lines) {
                        continue;
                    }
                    if !crate::noise_run::is_progress_frame(frame) {
                        dropped.push(frame);
                    }
                }
            }
            if dropped.is_empty() {
                passed.push("frame_content".to_string());
            } else {
                failed.push((
                    "frame_content".to_string(),
                    format!(
                        "{} dropped frame(s) were not progress output; first: {:?}",
                        dropped.len(),
                        dropped.first(),
                    ),
                ));
            }
        }

        // Compute confidence: ratio of passed checks to total checks. This is
        // diagnostic only — it says how much of the invariant set survived, not
        // whether the output is safe to show.
        //
        // Special case: preservation is a "sentinel" check. If it fails, the
        // LLM will likely try to dereference a token (filename, URL, identifier)
        // that no longer exists in the compressed output, which causes
        // cascading failures in agent sessions (the exact bug class that
        // produced fixes fd4603d, f6dc86c, b8bd0d7). Cap confidence at 0.5
        // when preservation fails so the number reads as "do not trust this".
        let total = passed.len() + failed.len();
        let mut confidence = if total == 0 {
            1.0
        } else {
            passed.len() as f64 / total as f64
        };
        let preservation_failed = failed.iter().any(|(k, _)| k == "preservation");
        if preservation_failed {
            confidence = confidence.min(0.5);
        }

        // Every content check is a hard invariant: a single failure means the
        // output lost something the caller asked us to keep. Averaging used to
        // let one failure through at 5/6 = 0.83, well above the old 0.6
        // threshold, so a missing file path or dropped error line shipped
        // silently.
        //
        // `min_retention` is the one advisory check. Shrinking a 120-line log
        // to one representative line plus a fold marker is a 3% ratio and the
        // *correct* result; the content checks are what prove nothing was
        // lost. Retention stays in `checks_failed` as a diagnostic and as a
        // confidence penalty, but it does not send the caller back to lossless.
        const ADVISORY_CHECKS: [&str; 1] = ["min_retention"];
        let fallback_triggered = failed
            .iter()
            .any(|(check, _)| !ADVISORY_CHECKS.contains(&check.as_str()));

        VerifyResult {
            passed: failed.is_empty(),
            confidence,
            checks_passed: passed,
            checks_failed: failed,
            fallback_triggered,
        }
    }

    /// Check if a verify result warrants fallback to safer compression.
    pub fn should_fallback(result: &VerifyResult) -> bool {
        result.fallback_triggered
    }

    /// Invariants for a per-command formatter's output. Empty means the
    /// formatter kept its contract.
    ///
    /// A formatter is not the pipeline. Its job is to drop noise (progress
    /// lines, per-test `ok` rows, build timings), so the retention and
    /// preservation checks that keep the pipeline honest would reject every
    /// legitimate formatter. What a formatter may never do is drop or rewrite
    /// a line that carries diagnostic signal: that is the loss the Safe-route
    /// gate exists to catch.
    ///
    /// Lines are compared trimmed, so re-indenting a trace is allowed.
    pub fn formatter_losses(original: &str, formatted: &str) -> Vec<String> {
        let haystack: Vec<&str> = formatted.lines().map(str::trim).collect();
        let mut missing: Vec<&str> = Vec::new();
        for line in original.lines() {
            if !carries_signal(line) {
                continue;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() || haystack.contains(&trimmed) {
                continue;
            }
            if !missing.contains(&trimmed) {
                missing.push(trimmed);
            }
        }
        if missing.is_empty() {
            Vec::new()
        } else {
            let sample: Vec<&str> = missing.iter().take(3).copied().collect();
            vec![format!(
                "{} signal line(s) dropped or rewritten, e.g. {:?}",
                missing.len(),
                sample
            )]
        }
    }
}

/// Whether `compressed` declares that content was dropped.
///
/// Only markers sqz itself emits count. Each one names the quantity that went
/// missing, so a reader can tell "this is a summary of 5840 bytes" from "this
/// is all 5840 bytes":
///
///   - `[110 low-information segments omitted]` (entropy truncator)
///   - `[... 4000 chars omitted: output exceeded the 8000-token cap ...]`
///   - `[×119 similar lines folded]` (log template fold)
///   - `// ... 12 lines omitted ...` / `...+7 more` (list truncation)
///
/// Requires the bracket/paren form rather than a bare word, so a compiler
/// message that happens to contain "truncated" cannot license a silent loss.
///
/// A `[xN frames]` marker is held to a stricter standard than the word markers:
/// it is the residue of a carriage-return collapse, so it only accounts for
/// dropped content when the input really had a redraw capture behind it. See
/// `marker_residue_is_cr_line`.
fn declares_omission(original: &str, compressed: &str) -> bool {
    for line in compressed.lines() {
        let trimmed = line.trim();
        if has_frame_marker(trimmed) && marker_residue_is_cr_line(original, trimmed) {
            return true;
        }
        let lower = trimmed.to_lowercase();
        let marked = trimmed.starts_with('[')
            || trimmed.starts_with("//")
            || trimmed.starts_with("...+")
            || trimmed.starts_with('…');
        if !marked {
            continue;
        }
        if lower.contains("omitted")
            || lower.contains("similar lines")
            || lower.contains("elided")
            || lower.contains("lines folded")
            || lower.contains("chars hidden")
        {
            return true;
        }
    }
    false
}

/// Whether `text` carries a carriage-return frame collapse marker.
///
/// A redraw capture is one newline-free line whose frames are separated by
/// carriage returns, so the collapse marker lands at the end of the line
/// rather than at its start. It counts as a declared omission only when it
/// names a run of at least two frames; a single frame is not a collapse.
fn has_frame_marker(text: &str) -> bool {
    let mut from = 0;
    while let Some(rel) = text[from..].find("[x") {
        let start = from + rel;
        let rest = &text[start + 2..];
        let digits = rest
            .as_bytes()
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if digits > 0 && rest[digits..].starts_with(" frames]") {
            if let Ok(frames) = rest[..digits].parse::<usize>() {
                if frames >= 2 {
                    let after = &rest[digits + " frames]".len()..];
                    if after.trim().is_empty() && !text[..start].trim().is_empty() {
                        return true;
                    }
                }
            }
        }
        from = start + 2;
    }
    false
}

/// Whether a frame from a carriage-return capture survives in the compressed
/// text as a whole line: either on its own, or as the residue before a
/// `[xN frames]` marker. Substring matching is deliberately not enough, since
/// a content row hidden inside a longer line would read as retained while the
/// collapse actually dropped it.
fn frame_kept(frame: &str, kept_lines: &[&str]) -> bool {
    kept_lines.iter().any(|line| {
        if *line == frame {
            return true;
        }
        if !has_frame_marker(line) {
            return false;
        }
        // `has_frame_marker` only accepts a marker with an empty tail, so the
        // validated marker is the line's last `[x` occurrence.
        match line.rfind("[x") {
            Some(start) => line[..start].trim_end() == frame,
            None => false,
        }
    })
}

/// Whether any line of `text` carries a frame collapse marker.
fn carries_frame_marker(text: &str) -> bool {
    text.lines().any(|line| has_frame_marker(line.trim()))
}

/// Whether the text preceding a frame marker on `marker_line` came from an
/// original line that carried carriage returns.
///
/// The marker names the frames the collapse removed, and frames only exist
/// behind a carriage return. A marker sitting on a line whose source had no
/// carriage return accounts for nothing, so it must not license the loss.
fn marker_residue_is_cr_line(original: &str, marker_line: &str) -> bool {
    let Some(index) = marker_line.find("[x") else {
        return false;
    };
    let residue = marker_line[..index].trim();
    original
        .lines()
        .filter(|line| line.contains('\r'))
        .any(|line| residue.is_empty() || line.contains(residue))
}

/// Whether `line` carries diagnostic signal a formatter must not drop.
///
/// Deliberately narrow: failure wording, error/exception markers, and
/// `path:line:col` locations. Everything else is noise a formatter may drop.
fn carries_signal(line: &str) -> bool {
    let lower = line.to_lowercase();
    const MARKERS: [&str; 12] = [
        "error",
        "warning",
        "fatal",
        "panic",
        "exception",
        "failed",
        "failure",
        "assert",
        "traceback",
        "backtrace",
        "stack trace",
        "<<<",
    ];
    if MARKERS.iter().any(|m| lower.contains(m)) && has_content_beyond_markers(line, &MARKERS) {
        return true;
    }
    has_source_location(line)
}

/// Whether `line` says anything besides the marker word itself.
///
/// A bare `failures:` or `FAILURE:` heading is structural noise a formatter may
/// collapse into its own section header; the lines under it are what matter.
/// Strip every marker word and see whether four alphabetic characters survive.
fn has_content_beyond_markers(line: &str, markers: &[&str]) -> bool {
    let mut rest = line.to_lowercase();
    for marker in markers {
        rest = rest.replace(marker, " ");
    }
    let bytes = rest.as_bytes();
    let mut run = 0;
    for &b in bytes {
        if b.is_ascii_alphabetic() {
            run += 1;
            if run >= 4 {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Whether `line` contains a `path:line[:col]` style source location.
fn has_source_location(line: &str) -> bool {
    for token in line.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| c == ',' || c == ')' || c == '(' || c == ';');
        let mut parts = trimmed.rsplit(':');
        let mut digits = 0;
        for _ in 0..2 {
            match parts.next() {
                Some(part) if !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()) => {
                    digits += 1
                }
                _ => break,
            }
        }
        if digits > 0 && parts.next().is_some_and(|rest| rest.contains('.')) {
            return true;
        }
    }
    false
}

/// Top-level keys whose value the projection is not allowed to drop.
fn required_top_level_keys(value: &serde_json::Value) -> Vec<&str> {
    let strip_names = crate::json_projection::ProjectionConfig::default().strip_names;
    let map = match value {
        serde_json::Value::Object(map) => map,
        _ => return vec![],
    };
    map.iter()
        .filter(|(name, value)| {
            let bookkeeping = strip_names
                .iter()
                .any(|n| n.eq_ignore_ascii_case(name));
            !bookkeeping && carries_payload(value)
        })
        .map(|(name, _)| name.as_str())
        .collect()
}

/// `null`, `""`, `[]` and `{}` are placeholders, not payload.
fn carries_payload(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::String(s) => !s.trim().is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// Numeric literals whose loss would mean corruption rather than omission.
///
/// A literal is standalone when the character on either side is not part of an
/// identifier, so `1200 ms` counts and `req_7f3a9c21` does not.
///
/// Two scoping rules, chosen by whether the output declares an omission:
///
/// - No declaration: a line counts as surviving when its longest alphabetic
///   token appears in the output. Words intact with numbers gone is exactly the
///   corruption signature this check exists for (`fetched 3 packages in 1200
///   ms` → `fetched packages in ms`).
/// - Declared omission: only signal lines supply required numbers. A token
///   anchor cannot work on summarised bulk data, because 300 test rows share
///   the token `tests` and 300 progress bars share `PASSED`, so the anchor
///   would demand every counter in the block that the declaration just said
///   was left out. Signal lines must survive any reduction, so their numbers
///   are always required.
///
/// The check is a spot check, not a proof. Stages that re-encode wholesale
/// (TOON, projection) reformat lines, so containment does not hold and the JSON
/// key check is what holds them to account.
fn numbers_on_surviving_lines<'a>(
    original: &'a str,
    compressed: &str,
    declared_omission: bool,
) -> Vec<&'a str> {
    const MAX_CHECKED: usize = 10;

    let mut out: Vec<&'a str> = Vec::new();
    for line in original.lines() {
        let signal = carries_signal(line);
        let survived = if declared_omission {
            signal
        } else {
            signal
                || longest_alpha_token(line).is_some_and(|anchor| compressed.contains(anchor))
        };
        if !survived {
            continue;
        }
        for number in standalone_numbers(line) {
            if out.len() >= MAX_CHECKED {
                return out;
            }
            if !out.contains(&number) {
                out.push(number);
            }
        }
    }
    out
}

/// Longest run of ASCII letters in `line`, used as the line's fingerprint.
fn longest_alpha_token(line: &str) -> Option<&str> {
    let mut best: Option<&str> = None;
    let mut start = 0;
    let bytes = line.as_bytes();
    while start < bytes.len() {
        if !bytes[start].is_ascii_alphabetic() {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        if end - start >= 3 {
            let token = &line[start..end];
            if best.is_none_or(|b| token.len() > b.len()) {
                best = Some(token);
            }
        }
        start = end;
    }
    best
}

/// Standalone numeric literals in `text` (see `numbers_on_surviving_lines`).
fn standalone_numbers(text: &str) -> Vec<&str> {
    let is_num = |c: u8| c.is_ascii_digit() || c == b'.' || c == b'-';
    let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !is_num(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_num(bytes[i]) {
            i += 1;
        }
        let end = i;
        let glued_left = start > 0 && is_ident(bytes[start - 1]);
        let glued_right = end < bytes.len() && is_ident(bytes[end]);
        if glued_left || glued_right {
            continue;
        }
        if let Some(literal) = text.get(start..end) {
            if literal.len() >= 2 && literal.parse::<f64>().is_ok() {
                out.push(literal);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Preservation-token extractor
// ---------------------------------------------------------------------------
//
// Pulls out identifier-shaped substrings from input that the LLM may try to
// dereference. The verifier requires these tokens to appear somewhere in the
// compressed output — if too many go missing, the compression is rejected
// and the caller falls back to Safe mode.
//
// Design notes:
// - Byte-level ASCII scan. No regex crate dependency; avoids ReDoS.
// - Conservative by design: false positives (over-preservation) cause at
//   worst a missed compression opportunity, whereas false negatives cause
//   silent data loss. We err toward flagging more.
// - Deduplicates tokens (each unique token counted once).
// - Caps the scan at 1 MB of input to bound worst-case runtime. Larger
//   inputs are truncated for scanning only; the actual compression still
//   processes the full input.

const MAX_SCAN_BYTES: usize = 1024 * 1024;
const MAX_TOKENS: usize = 500;

/// Scan input for preservation tokens: filesystem paths, URLs, backtick-quoted
/// code identifiers, environment variable names, and version numbers.
fn extract_preservation_tokens(input: &str) -> Vec<String> {
    let scan = crate::text_boundary::truncate_str(input, MAX_SCAN_BYTES);
    let bytes = scan.as_bytes();
    let mut tokens: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    let mut i = 0;
    while i < bytes.len() && tokens.len() < MAX_TOKENS {
        let b = bytes[i];

        // Backtick-quoted identifier: `foo_bar`, `Type::method`, `api::v1`
        if b == b'`' {
            if let Some(end) = find_closing(bytes, i + 1, b'`') {
                let slice = &scan[i + 1..end];
                // Must look like an identifier (not prose): contain at least
                // one non-space char and no spaces unless it's path-like.
                if !slice.is_empty()
                    && slice.len() <= 200
                    && is_identifier_or_path_content(slice)
                {
                    tokens.insert(slice.to_string());
                }
                i = end + 1;
                continue;
            }
        }

        // Environment variable: $HOME, $PATH, ${FOO}
        if b == b'$' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if next == b'{' {
                if let Some(end) = find_closing(bytes, i + 2, b'}') {
                    let slice = &scan[i + 2..end];
                    if is_env_name(slice) {
                        tokens.insert(format!("${{{}}}", slice));
                    }
                    i = end + 1;
                    continue;
                }
            } else if next.is_ascii_uppercase() || next == b'_' {
                // Bare $VARNAME — consume uppercase/underscore/digit run
                let start = i + 1;
                let mut j = start;
                while j < bytes.len()
                    && (bytes[j].is_ascii_uppercase()
                        || bytes[j] == b'_'
                        || bytes[j].is_ascii_digit())
                {
                    j += 1;
                }
                if j > start {
                    tokens.insert(format!("${}", &scan[start..j]));
                    i = j;
                    continue;
                }
            }
        }

        // URL: detect common protocol prefixes
        if is_url_start(bytes, i) {
            let end = scan_url_end(bytes, i);
            if end > i + 8 {
                // min "http://x"
                tokens.insert(scan[i..end].to_string());
                i = end;
                continue;
            }
        }

        // Path or path-like token. Must have at least one '/' with alphanum
        // on both sides. Starts with '/', '.', or alphanum; ends at whitespace
        // or unambiguous terminator.
        if is_path_start(bytes, i) {
            let end = scan_path_end(bytes, i);
            if end > i {
                let slice = &scan[i..end];
                // Require at least one '/' for path-ness.
                if slice.contains('/') && is_plausible_path(slice) {
                    tokens.insert(slice.to_string());
                    i = end;
                    continue;
                }
            }
        }

        // Version number: digit.digit(.digit)+, optional 'v' prefix, optional suffix
        if b.is_ascii_digit() || (b == b'v' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()) {
            let end = scan_version_end(bytes, i);
            if end > i {
                let slice = &scan[i..end];
                if is_version(slice) {
                    tokens.insert(slice.to_string());
                    i = end;
                    continue;
                }
            }
        }

        i += 1;
    }

    tokens.into_iter().collect()
}

fn find_closing(bytes: &[u8], start: usize, target: u8) -> Option<usize> {
    // Look up to 256 bytes forward for the closing char. Anything longer
    // than that is almost certainly not a single token — give up.
    let end = (start + 256).min(bytes.len());
    bytes[start..end].iter().position(|&b| b == target).map(|off| start + off)
}

fn is_identifier_or_path_content(s: &str) -> bool {
    // Reject if it's mostly whitespace or contains multiple spaces (prose).
    // Allow single spaces (e.g. `some command --flag` in docs is prose, but
    // `cargo test` in docs is a command; we treat both conservatively as
    // preserve-worthy since splitting would lose the intent).
    let space_count = s.bytes().filter(|&b| b == b' ').count();
    if space_count > 3 {
        return false;
    }
    // Must contain at least one "identifier-ish" byte.
    s.bytes().any(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'/' || b == b':')
}

fn is_env_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn is_url_start(bytes: &[u8], i: usize) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"https://", b"http://", b"git://", b"ssh://", b"ftp://",
        b"file://", b"git@", b"ws://", b"wss://",
    ];
    PREFIXES.iter().any(|p| bytes[i..].starts_with(p))
}

fn scan_url_end(bytes: &[u8], start: usize) -> usize {
    // URL ends at whitespace, quote, angle bracket, comma followed by space,
    // or closing paren/bracket at end-of-sentence. Cap at 2KB.
    let cap = (start + 2048).min(bytes.len());
    let mut i = start;
    while i < cap {
        let b = bytes[i];
        if b == b' ' || b == b'\t' || b == b'\n' || b == b'\r'
            || b == b'"' || b == b'\'' || b == b'<' || b == b'>'
            || b == b'`'
        {
            break;
        }
        i += 1;
    }
    // Trim trailing punctuation that's usually sentence, not URL.
    while i > start {
        let last = bytes[i - 1];
        if last == b'.' || last == b',' || last == b';' || last == b':'
            || last == b')' || last == b']' || last == b'!' || last == b'?'
        {
            i -= 1;
        } else {
            break;
        }
    }
    i
}

fn is_path_start(bytes: &[u8], i: usize) -> bool {
    if i >= bytes.len() {
        return false;
    }
    // Path start can't follow an alphanum (otherwise we'd split identifiers).
    if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
        return false;
    }
    let b = bytes[i];
    b == b'/' || b == b'.' || b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn scan_path_end(bytes: &[u8], start: usize) -> usize {
    // Path characters: alphanum, '_', '-', '.', '/', and nothing else.
    // Cap at 512 bytes to avoid pathological inputs.
    let cap = (start + 512).min(bytes.len());
    let mut i = start;
    while i < cap {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.' || b == b'/' {
            i += 1;
        } else {
            break;
        }
    }
    // Trim trailing '.' that's probably sentence punctuation.
    while i > start && bytes[i - 1] == b'.' {
        i -= 1;
    }
    i
}

fn is_plausible_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    let slash = match bytes.iter().position(|&b| b == b'/') {
        Some(p) => p,
        None => return false,
    };
    // Require: something before the slash (so "/" alone isn't a path), OR
    // content after the slash (so a path can start with '/'). Also require
    // at least one alphabetic byte anywhere, to reject "3/4" fractions.
    let has_before = slash > 0;
    let has_after = slash + 1 < bytes.len();
    if !has_before && !has_after {
        return false;
    }
    bytes.iter().any(|b| b.is_ascii_alphabetic())
}

fn scan_version_end(bytes: &[u8], start: usize) -> usize {
    let cap = (start + 64).min(bytes.len());
    let mut i = start;
    while i < cap {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'.' || b == b'-' {
            i += 1;
        } else {
            break;
        }
    }
    i
}

fn is_version(s: &str) -> bool {
    // Semver-ish: needs at least two '.' with digits on both sides.
    // Optional leading 'v'. Optional pre-release suffix.
    let trimmed = s.strip_prefix('v').unwrap_or(s);
    let dots = trimmed.bytes().filter(|&b| b == b'.').count();
    if dots < 2 {
        return false;
    }
    // First segment must be digits.
    let first_segment: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if first_segment.is_empty() {
        return false;
    }
    // Second segment must start with digit (after first '.').
    let after_first: &str = &trimmed[first_segment.len() + 1..];
    after_first.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_identical_passes_all() {
        let text = "error: something went wrong\nfile: src/main.rs\n";
        let result = Verifier::verify(text, text);
        assert!(result.passed);
        assert!((result.confidence - 1.0).abs() < f64::EPSILON);
        assert!(!result.fallback_triggered);
    }

    #[test]
    fn verify_empty_input_passes() {
        let result = Verifier::verify("", "");
        assert!(result.passed);
    }

    #[test]
    fn verify_detects_missing_error_line() {
        let original = "error: connection refused\nsome other content here\n";
        let compressed = "some other content here\n"; // error line stripped
        let result = Verifier::verify(original, compressed);
        assert!(!result.passed);
        assert!(result.checks_failed.iter().any(|(k, _)| k == "error_lines"));
    }

    #[test]
    fn verify_detects_over_compression() {
        // Use content with multiple checkable markers so more checks fail
        let original = "error: critical failure at line 42\n@@ -1,5 +1,5 @@\n/path/to/file.rs\nvalue: 12345\n".repeat(20);
        let compressed = "x"; // almost nothing retained
        let result = Verifier::verify(&original, compressed);
        assert!(!result.passed);
        assert!(result.checks_failed.iter().any(|(k, _)| k == "min_retention"));
        assert!(result.fallback_triggered, "should trigger fallback: confidence={:.2}", result.confidence);
    }

    #[test]
    fn verify_json_keys_preserved() {
        let original = r#"{"id":1,"name":"Alice","status":"active"}"#;
        let compressed = r#"TOON:{id:1,name:"Alice",status:"active"}"#;
        let result = Verifier::verify(original, compressed);
        assert!(result.checks_passed.contains(&"json_keys".to_string()));
    }

    #[test]
    fn verify_detects_missing_json_keys() {
        let original = r#"{"id":1,"name":"Alice","status":"active","role":"admin","email":"a@b.com","created":"2024-01-01"}"#;
        let compressed = r#"TOON:{id:1}"#; // only 1 of 6 keys retained (17%)
        let result = Verifier::verify(original, compressed);
        assert!(result.checks_failed.iter().any(|(k, _)| k == "json_keys"),
            "should fail json_keys when <50% of keys retained");
    }

    #[test]
    fn verify_diff_hunks_preserved() {
        let original = "@@ -1,5 +1,5 @@\n-old\n+new\n context\n";
        let compressed = "@@ -1,5 +1,5 @@\n-old\n+new\n";
        let result = Verifier::verify(original, compressed);
        assert!(result.checks_passed.contains(&"diff_hunks".to_string()));
    }

    #[test]
    fn verify_detects_missing_diff_hunks() {
        let original = "@@ -1,5 +1,5 @@\n-old\n+new\n";
        let compressed = "-old\n+new\n"; // hunk header stripped
        let result = Verifier::verify(original, compressed);
        assert!(result.checks_failed.iter().any(|(k, _)| k == "diff_hunks"));
    }

    #[test]
    fn fallback_threshold_triggers_correctly() {
        // Create a result that fails most checks
        let original = "error: critical failure\n@@ -1,5 +1,5 @@\n/path/to/file.rs:42\n";
        let compressed = "x"; // almost nothing retained
        let result = Verifier::verify(original, compressed);
        assert!(result.fallback_triggered, "should trigger fallback on low confidence");
    }

    // ── Real-world coding session patterns ────────────────────────────────

    #[test]
    fn verify_cargo_test_output_preserved() {
        let original = "running 47 tests\ntest engine::tests::test_compress ... ok\ntest pipeline::tests::compress_json ... ok\ntest result: ok. 47 passed; 0 failed; 0 ignored; finished in 2.34s\n";
        let compressed = "47 tests\ntest result: ok. 47 passed; 0 failed; finished in 2.34s\n";
        let result = Verifier::verify(original, compressed);
        // Should pass — key info retained, no error lines, no JSON
        assert!(result.confidence >= 0.7, "cargo test output should verify well: {:.2}", result.confidence);
    }

    #[test]
    fn verify_rust_compile_error_preserved() {
        let original = "error[E0308]: mismatched types\n --> src/main.rs:42:5\n  |\n42 |     let x: i32 = \"hello\";\n  |                  ^^^^^^^ expected `i32`, found `&str`\n\nerror: aborting due to previous error\n";
        let compressed = "error[E0308]: mismatched types\n --> src/main.rs:42:5\nerror: aborting due to previous error\n";
        let result = Verifier::verify(original, compressed);
        // Error lines must be retained
        assert!(result.checks_passed.contains(&"error_lines".to_string()),
            "error lines should be preserved");
    }

    #[test]
    fn verify_git_log_output() {
        let original = "commit a1b2c3d4\nAuthor: Ojus Chugh <ojuschugh@gmail.com>\nDate:   Sun Apr 12 10:00:00 2026\n\n    feat: Add compression engine\n\ncommit b2c3d4e5\nAuthor: Ojus Chugh <ojuschugh@gmail.com>\nDate:   Sat Apr 11 15:30:00 2026\n\n    fix: Handle edge case\n";
        let compressed = "commit a1b2c3d4\n    feat: Add compression engine\ncommit b2c3d4e5\n    fix: Handle edge case\n";
        let result = Verifier::verify(original, compressed);
        assert!(result.confidence >= 0.7, "git log should verify well: {:.2}", result.confidence);
    }

    #[test]
    fn verify_json_api_with_stripped_nulls() {
        // Simulates what the pipeline does: strip null fields, TOON encode
        let original = r#"{"id":1,"name":"Alice","debug_info":null,"trace_id":null,"status":"active"}"#;
        let compressed = r#"TOON:{id:1,name:"Alice",status:"active"}"#;
        let result = Verifier::verify(original, compressed);
        // 3 of 5 keys retained (60%) — should pass the 50% threshold
        assert!(result.checks_passed.contains(&"json_keys".to_string()),
            "60% key retention should pass: {:?}", result.checks_failed);
    }

    // ── Preservation-token extractor tests ──────────────────────────────

    #[test]
    fn extract_detects_absolute_paths() {
        let tokens = extract_preservation_tokens("see /etc/myapp/config.yml for details");
        assert!(tokens.contains(&"/etc/myapp/config.yml".to_string()),
            "absolute path should be extracted: {:?}", tokens);
    }

    #[test]
    fn extract_detects_relative_paths() {
        let tokens = extract_preservation_tokens("edit src/main.rs and tests/util.rs");
        assert!(tokens.contains(&"src/main.rs".to_string()), "{:?}", tokens);
        assert!(tokens.contains(&"tests/util.rs".to_string()), "{:?}", tokens);
    }

    #[test]
    fn extract_detects_directory_listing_entries() {
        // The Reddit case: `packages/` directory listing
        let input = "drwxr-xr-x  user staff  192 Apr 18 packages/\n\
                     drwxr-xr-x  user staff   96 Apr 18 configuration/\n";
        let tokens = extract_preservation_tokens(input);
        // These should appear as path-like tokens (they have `/`)
        assert!(tokens.iter().any(|t| t.contains("packages")),
            "should extract packages: {:?}", tokens);
        assert!(tokens.iter().any(|t| t.contains("configuration")),
            "should extract configuration: {:?}", tokens);
    }

    #[test]
    fn extract_detects_urls() {
        let input = "clone from https://github.com/example/repository and \
                     read https://docs.example.com/guide.";
        let tokens = extract_preservation_tokens(input);
        assert!(tokens.contains(&"https://github.com/example/repository".to_string()),
            "{:?}", tokens);
        assert!(tokens.iter().any(|t| t.starts_with("https://docs.example.com")),
            "{:?}", tokens);
    }

    #[test]
    fn extract_detects_backtick_identifiers() {
        let tokens = extract_preservation_tokens(
            "use `SqzEngine::new` and `CompressionPipeline::compress`"
        );
        assert!(tokens.contains(&"SqzEngine::new".to_string()), "{:?}", tokens);
        assert!(tokens.contains(&"CompressionPipeline::compress".to_string()), "{:?}", tokens);
    }

    #[test]
    fn extract_detects_env_vars() {
        let tokens = extract_preservation_tokens("set $HOME and ${FOO_BAR} and $PATH");
        assert!(tokens.contains(&"$HOME".to_string()), "{:?}", tokens);
        assert!(tokens.contains(&"${FOO_BAR}".to_string()), "{:?}", tokens);
        assert!(tokens.contains(&"$PATH".to_string()), "{:?}", tokens);
    }

    #[test]
    fn extract_detects_version_numbers() {
        let tokens = extract_preservation_tokens(
            "upgrade to 1.2.3 from v0.7.0 and pin 2.0.0-beta.1"
        );
        assert!(tokens.iter().any(|t| t.starts_with("1.2.3")), "{:?}", tokens);
        assert!(tokens.iter().any(|t| t.starts_with("v0.7.0")), "{:?}", tokens);
    }

    #[test]
    fn extract_ignores_prose() {
        // Plain prose without paths/URLs/identifiers should produce no tokens
        let tokens = extract_preservation_tokens(
            "The quick brown fox jumps over the lazy dog. Lorem ipsum dolor sit amet."
        );
        assert!(tokens.is_empty(), "prose should yield no preservation tokens: {:?}", tokens);
    }

    #[test]
    fn extract_ignores_fractions_in_prose() {
        // "3/4 of the way" is not a path
        let tokens = extract_preservation_tokens("We completed 3/4 of the tasks");
        assert!(tokens.iter().all(|t| !t.contains("3/4")),
            "fraction should not be extracted as path: {:?}", tokens);
    }

    #[test]
    fn extract_scan_cap_lands_on_a_char_boundary() {
        let input = format!("{}{}", "x".repeat(MAX_SCAN_BYTES - 1), "日".repeat(50));
        assert!(Verifier::verify(&input, &input).passed);
        assert!(extract_preservation_tokens(&input).is_empty());
    }

    #[test]
    fn extract_caps_at_max_tokens() {
        // Generate input with far more than MAX_TOKENS paths
        let mut input = String::new();
        for i in 0..1000 {
            input.push_str(&format!("file_{}/sub_{}.txt ", i, i));
        }
        let tokens = extract_preservation_tokens(&input);
        assert!(tokens.len() <= MAX_TOKENS, "should cap at {MAX_TOKENS}, got {}", tokens.len());
    }

    // ── Preservation check integration tests (regression for session bugs) ─

    #[test]
    fn verify_rejects_packages_to_pkgs_rewrite() {
        // Reddit bug: `packages` directory renamed to `pkgs` in output
        let original = "drwxr-xr-x  user staff  192 Apr 18 packages/\n\
                        drwxr-xr-x  user staff  128 Apr 18 documentation/\n";
        let compressed = "drwxr-xr-x  user staff  192 Apr 18 pkgs/\n\
                          drwxr-xr-x  user staff  128 Apr 18 docs/\n";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_failed.iter().any(|(k, _)| k == "preservation"),
            "should fail preservation when packages→pkgs: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_rejects_config_path_rewrite() {
        // /etc/myapp/configuration/ → /etc/myapp/config/
        let original = "check /etc/myapp/configuration/default.yml for errors";
        let compressed = "check /etc/myapp/config/default.yml for errors";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_failed.iter().any(|(k, _)| k == "preservation"),
            "should fail preservation when path segment rewritten: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_rejects_github_repo_rewrite() {
        // github.com/.../repository → github.com/.../repo
        let original = "origin  https://github.com/example/repository (fetch)";
        let compressed = "origin  https://github.com/example/repo (fetch)";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_failed.iter().any(|(k, _)| k == "preservation"),
            "should fail preservation when URL path rewritten: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_rejects_drops_filenames_entirely() {
        // RLE pattern-run bug: 4 directory lines collapsed to a summary
        let original = "drwxr-xr-x packages/\n\
                        drwxr-xr-x configuration/\n\
                        drwxr-xr-x documentation/\n\
                        drwxr-xr-x environment/\n";
        let compressed = "drwxr-xr-x ... [×4, varying: 4 unique values]\n";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_failed.iter().any(|(k, _)| k == "preservation"),
            "should fail preservation when filenames dropped: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_accepts_lossless_dedup_output() {
        // Legitimate dedup: original content is fully represented in output
        let original = "see /etc/myapp/default.yml and src/main.rs";
        let compressed = "see /etc/myapp/default.yml and src/main.rs";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_passed.contains(&"preservation".to_string()),
            "identical content must pass preservation: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_accepts_json_null_stripped() {
        // stripping null fields from JSON should leave paths in values intact
        let original = r#"{"path":"/etc/foo.yml","debug":null,"log":"/var/log/app.log"}"#;
        let compressed = r#"TOON:{path:"/etc/foo.yml",log:"/var/log/app.log"}"#;
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_passed.contains(&"preservation".to_string()),
            "null-stripping must not trip preservation: {:?}", result.checks_failed
        );
    }

    #[test]
    fn verify_accepts_empty_input() {
        // No preservation tokens in empty input → check passes vacuously
        let result = Verifier::verify("", "");
        assert!(result.checks_passed.contains(&"preservation".to_string()));
    }

    #[test]
    fn preservation_failure_triggers_fallback() {
        // Even if all other checks pass, a preservation failure must drop
        // confidence below the fallback threshold. This is the defense we
        // set up against the bug class from the April 18 audit session
        // (fd4603d / f6dc86c / b8bd0d7).
        let original = "commit: check /etc/myapp/configuration/default.yml\n\
                        file: src/main.rs line 42\n";
        let compressed = "commit: check /etc/myapp/config/default.yml\n\
                          file: src/main.rs line 42\n";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_failed.iter().any(|(k, _)| k == "preservation"),
            "preservation should fail"
        );
        assert!(
            result.fallback_triggered,
            "preservation failure alone must trigger fallback (confidence={:.2})",
            result.confidence
        );
    }

    #[test]
    fn verify_is_linear_on_error_dense_input() {
        let input = |bytes: usize| {
            let mut s = String::new();
            let mut i = 0;
            while s.len() < bytes {
                s.push_str(&format!(
                    "worker {i}: error: request {i} timed out after 30s\n"
                ));
                s.push_str(&format!("@@ -{i},7 +{i},8 @@ fn handler_{i}()\n"));
                i += 1;
            }
            s
        };
        let quote = |s: &str| s.lines().map(|l| format!("> {l}\n")).collect::<String>();
        let (small, large) = (input(100 << 10), input(1 << 20));
        let (small_quoted, large_quoted) = (quote(&small), quote(&large));
        for compressed in [&large, &large_quoted] {
            let result = Verifier::verify(&large, compressed);
            assert!(result.checks_passed.contains(&"error_lines".to_string()));
            assert!(result.checks_passed.contains(&"diff_hunks".to_string()));
        }
        let dropped = large_quoted.replace("request 9999 timed", "request timed");
        let result = Verifier::verify(&large, &dropped);
        assert!(result
            .checks_failed
            .iter()
            .any(|(k, m)| k == "error_lines" && m.starts_with("1 ")));
        let check = |input: &str, quoted: &str| {
            std::hint::black_box(Verifier::verify(input, input));
            std::hint::black_box(Verifier::verify(input, quoted));
        };
        let ratio = crate::text_search::time_ratio(
            || check(&small, &small_quoted),
            || check(&large, &large_quoted),
        );
        assert!(ratio < 25.0, "1 MB took {ratio:.1}x as long as 100 KB");
    }

    #[test]
    fn verify_accepts_declared_carriage_return_frame_collapse() {
        let original: String = (1..=20)
            .map(|i| format!("Processing file {i}/20 [{}%]\r", i * 5))
            .collect();
        let collapsed = crate::noise_run::collapse_noise_runs(&original, 4)
            .expect("collapse should succeed")
            .text;
        assert!(
            collapsed.contains("[x"),
            "collapse must emit a frame marker: {collapsed:?}"
        );
        assert!(
            declares_omission(&original, &collapsed),
            "frame marker must declare an omission: {collapsed:?}"
        );
        let result = Verifier::verify(&original, &collapsed);
        assert!(
            !result.checks_failed.iter().any(|(k, _)| k == "numeric_values"),
            "collapsed frames must not fail numeric_values: {:?}",
            result.checks_failed
        );
        assert!(
            result
                .checks_failed
                .iter()
                .all(|(k, _)| k == "min_retention"),
            "only the advisory min_retention check may fail: {:?}",
            result.checks_failed
        );
        assert!(
            !result.fallback_triggered,
            "declared collapse must not fall back"
        );
    }

    #[test]
    fn mid_line_frame_marker_is_not_a_declared_omission() {
        let original = "downloaded report\nverified checksum\n";
        let compressed = "downloaded report [x3 frames] and verified checksum";
        assert!(
            !declares_omission(original, compressed),
            "a mid-line frame marker must not declare an omission: {compressed:?}"
        );
    }

    #[test]
    fn line_ending_frame_marker_is_a_declared_omission() {
        let original = "downloaded report\rverified checksum\r";
        let compressed = "verified checksum [x3 frames]   ";
        assert!(
            declares_omission(original, compressed),
            "a line-ending frame marker must declare an omission: {compressed:?}"
        );
    }

    #[test]
    fn frame_marker_without_a_carriage_return_source_is_not_declared() {
        let original = "downloaded report and verified checksum\n";
        let compressed = "downloaded report and verified checksum [x3 frames]\n";
        assert!(
            !declares_omission(original, compressed),
            "a frame marker with no carriage-return source must not declare an omission: {compressed:?}"
        );
    }

    #[test]
    fn frame_content_rejects_a_dropped_content_frame() {
        let original = "step one\rstep two\rstep three\r";
        let compressed = "step three [x3 frames]";
        let result = Verifier::verify(original, compressed);
        assert!(
            result
                .checks_failed
                .iter()
                .any(|(k, m)| k == "frame_content" && m.starts_with("2 ")),
            "a non-progress dropped frame must fail frame_content: {:?}",
            result.checks_failed
        );
        assert!(
            result.fallback_triggered,
            "frame_content is not advisory: {:?}",
            result.checks_failed
        );
    }

    #[test]
    fn frame_content_rejects_a_collapsed_csv_capture() {
        // A comma-delimited row is content, not progress display: it carries
        // no percentage, bar, or transfer-status shape, so a collapse that
        // folds a CSV capture down to one marked row has discarded data rows
        // and the marker must not be trusted.
        let greek = [
            "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota",
            "kappa", "lambda", "mu", "nu", "xi", "omicron", "pi", "rho", "sigma", "tau",
            "upsilon", "phi", "chi", "psi", "omega",
        ];
        let mut original = String::from("id,name,amount");
        for i in 1..=59 {
            let name = if i == 1 {
                "alpha"
            } else if i == 59 {
                "omega"
            } else {
                greek[(i - 1) % greek.len()]
            };
            let amount = 10.0 + (i as f64 - 1.0) * 89.0 / 58.0;
            original.push_str(&format!("\r{i},{name},{amount:.2}"));
        }
        original.push('\n');
        // Simulate the collapsing stage: only the last frame survives, behind
        // the validated marker it would have emitted.
        let compressed = "59,omega,99.00 [x59 frames]";
        let result = Verifier::verify(&original, compressed);
        assert!(
            result.fallback_triggered,
            "frame_content is not advisory: {:?}",
            result.checks_failed
        );
        assert!(
            result.checks_failed.iter().any(
                |(k, m)| k == "frame_content" && m.starts_with("59 ") && m.contains("id,name,amount")
            ),
            "a collapsed CSV capture must fail frame_content naming the header: {:?}",
            result.checks_failed
        );
    }

    #[test]
    fn frame_content_accepts_real_progress_redraws() {
        let original = "fetch 30%\rfetch 60%\rfetch 90%\r";
        let compressed = "fetch 90% [x3 frames]";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_passed.iter().any(|k| k == "frame_content"),
            "progress redraws must pass frame_content: {:?}",
            result.checks_failed
        );
    }

    #[test]
    fn frame_content_rejects_a_frame_hidden_inside_a_longer_line() {
        // Pins whole-line matching: "bravo frame" appears in the compressed
        // text only inside a longer unrelated line, never as its own line.
        // Substring matching would count that as retained and pass the check
        // silently, so this test fails under a regression to `contains`.
        let original = "alpha frame\rbravo frame\rcharlie frame\r";
        let compressed = "alpha frame\ncharlie frame\nthe bravo frame hides here [x3 frames]";
        let result = Verifier::verify(original, compressed);
        assert!(
            result
                .checks_failed
                .iter()
                .any(|(k, m)| k == "frame_content" && m.starts_with("1 ")),
            "a frame kept only inside a longer line must fail frame_content: {:?}",
            result.checks_failed
        );
        assert!(
            result.fallback_triggered,
            "frame_content is not advisory: {:?}",
            result.checks_failed
        );
    }

    #[test]
    fn frame_content_accepts_a_residue_before_its_marker() {
        // The residue ahead of a validated `[xN frames]` marker is the
        // collapse's surviving final frame, so a data line plus one marked
        // redraw must pass with no fallback.
        let original = "payload report\nfetch 30%\rfetch 60%\rfetch 90%\r";
        let compressed = "payload report\nfetch 90% [x3 frames]";
        let result = Verifier::verify(original, compressed);
        assert!(
            result.checks_passed.iter().any(|k| k == "frame_content"),
            "a marked residue line must pass frame_content: {:?}",
            result.checks_failed
        );
        assert!(
            !result.fallback_triggered,
            "an honest collapse must not fall back: {:?}",
            result.checks_failed
        );
    }
}
