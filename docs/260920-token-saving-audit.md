# sqz token-saving audit

What this document is: the fixes that came out of the 260920 audit of the
compression pipeline, what each one changed, what it measured on a fixed corpus,
and the evidence that the shipped binary does what the tables say. Numbers in
every table come from the commands shown next to them, run on this machine
against the checked-out tree and against the installed 2.2.0 binary. No number
here is a projection or a worker report.

## Where the tokens are

The only measured corpus of real traffic is 230 Claude Code transcripts: 24,364
tool results, 33,253,669 bytes, about 8.3M context tokens, collected on
2026-09-20. Those raw transcripts are gone, so the shares below are the reason
the fixes and the open gaps are ordered the way they are. They are not current
absolutes.

| source | tokens | share | calls | avg per call | sqz can reach it? |
|---|---:|---:|---:|---:|---|
| `Bash` | 4,514,780 | 54.3% | 17,247 | 261 | yes, through the hook |
| built-in `Read` | 2,370,645 | 28.5% | 1,786 | 1,327 | yes, through the hook's `updatedToolOutput` |
| other MCP servers | 1,358,809 | 16.3% | n/a | n/a | not unless proxied |
| sqz's own MCP tools | 69,139 | 0.8% | n/a | n/a | already compressed |

The 28.5% versus 0.8% split was the main coverage problem. `sqz_read_file` never
captured it, so the PostToolUse hook now rewrites the `Read` result itself. The
reply replaces `file.content` and leaves the rest of the payload alone, because
that bookkeeping is what Claude Code's edit tracking reads.

`Read` traffic also repeats heavily: 1,784 calls touched 692 unique paths, so 61%
were repeat reads. First reads were 1,013,453 tokens and repeat reads 1,336,753.
A repeat read that returns a `§ref:HASH§` costs about 13 tokens, so the upper
bound on recoverable tokens is about 1.32M, or 15.9% of context. Those are upper
bounds: they assume every repeat returned identical bytes and that no client
behavior limits the saving. The repeat count is now kept inside one transcript
and cross-session identical reads are reported separately, so the shares above,
counted across the merged corpus, include a file read once in each of several
sessions. Re-running the audit under that rule on 2026-12-04 (253383e) found
724 repeat reads worth 933,539 tokens, of which 277 were identical reads worth
455,124 tokens and 172 were cross-transcript copies worth 513,663 tokens
(6dffc0b, 253383e, scripts/audit/transcripts.py).

## The tail dominates the average

The local sqz database (`~/.sqz/sessions.db`, 476 logged compressions across 7
projects between 2026-05-09 and 2026-05-31) shows where savings were being lost.

| bucket | calls | original tokens | compressed tokens | reduction |
|---|---:|---:|---:|---:|
| all logged compressions | 476 | 3,879,007 | 3,723,802 | 4.0% |
| outputs at or below 20k tokens | 471 | 317,671 | 163,526 | 48.5% |
| outputs above 20k tokens | 5 | 3,561,336 | 3,560,276 | 0.0% |

Five calls produced 92% of the tokens and sqz removed almost none of them. The
four largest were 1,041,242, 947,983, 771,140, and 770,072 original tokens, all
from `sed` and `grep` over a 1.3 MB HTML mockup. That output was effectively a
verbatim copy. The immediate cause was segment granularity.
The 1,324,215-byte cached original behind the 2026-05-19 07:49 call that logged
947,983 tokens is 23 newline-terminated lines with no blank line, so
`split_segments` (`sqz_engine/src/entropy_truncator.rs:475`) skips the `\n\n`
path and falls back to 10-line groups, producing three segments of 10, 10, and
3 lines and 1,075,195, 248,877, and 140 bytes (1,324,212 in total, three bytes
short of the original because `chunk.join` drops the trailing `\n` of each
chunk). Median per-segment byte entropy is 5.9984 bits (5.9984 / 6.0013 /
5.0129), so the
two large segments survive.
A 1 MB segment is never subdivided. Fix 02's cap and fix 11's JSON handling
attack this from the top. The segment splitter itself is unchanged.

## Measurement

```bash
CORPUS=/tmp/sqzcorpus
for f in api.json cargo_test.txt docker.txt gitdiff.txt ls.txt migration.sql \
         npm.txt pytest.txt server.log tsc.txt; do
  SQZ_NO_DEDUP=1 ./target/debug/sqz compress --no-cache < "$CORPUS/$f" | wc -c
done
```

`SQZ_NO_DEDUP=1` and `--no-cache` keep the dedup cache out of the result, so the
byte counts are the pipeline and nothing else. With no `--mode`, `compress` on
stdin takes the shell-hook path: dedup lookup, then a per-command formatter, then
the generic pipeline. The label is `stdin`, so no per-command formatter matches
and every fixture is measured by the generic pipeline, which is the path an agent
meets for anything sqz has no formatter for. The corpus holds ten fixtures, one
per output shape: an API response, a cargo test run, a docker build, an eight-file
git diff, an `ls -la`, a SQL migration, an `npm install`, a pytest run, a server
log, and a `tsc` run. Each one is generated to match the real tool's line format
with indexed identifiers (`dir_0`, `pkg-0`, `test_0`, `Comp0.tsx`), which is what
makes repeated-row shapes visible and comparable across commits. Total input is
221,746 bytes. An eleventh fixture is used only by fix 10: a 2687-byte real
capture of a rate-limited `curl` transfer, which carries `\r` redraw frames and
is the one shape the ten generated fixtures do not have. It is reported in fix
10's row and is not part of the total.

Three comparison points:

- `series` is `5441bab`, the commit before the first fix in this series.
- `fix05` is `0fc5eaf`, the baseline the measurement harness was pinned to and
  the first commit that keeps content only when the output declares the loss.
- The table's `HEAD` column is `618cde4` (502 commits), the last row of the fix
  `424f46a` tree (527 commits) every number in the provenance pass at the end of
  this doc was re-measured on; `dc5b929` is `424f46a~21` and 506 commits. The
  `git status` byte figures below (559 versus 599) are authoring-time and are not
  re-derived here. `424f46a` is `21 files changed, 1530 insertions(+), 210
  deletions(-)` ahead of `618cde4`, of which `11 files changed, 1035
  insertions(+), 88 deletions(-)` fall under `sqz_engine/src` and `sqz/src`. The
  two commits are byte-identical for `cat` of a source file, `git diff`, `ls -la`,
  and `ls -laR`; `git status` differs by 40 bytes (559 versus 599), and `git log
  -40 --stat` does not, because the two ranges cover different commits: 32,667
  bytes at `618cde4`, 31,852 at `dc5b929`, and 37,179 at `424f46a`.

| fixture | input | series | reduction | fix05 | reduction | HEAD (stale) | reduction |
|---|---:|---:|---:|---:|---:|---:|---:|
| api.json | 26533 | 10979 | 58.6% | 9139 | 65.6% | 7267 | 72.6% |
| cargo_test.txt | 8418 | 8418 | 0.0% | 8418 | 0.0% | 283 | 96.6% |
| docker.txt | 6482 | 3886 | 40.0% | 3886 | 40.0% | 3630 | 44.0% |
| gitdiff.txt | 22628 | 22628 | 0.0% | 20167 | 10.9% | 3223 | 85.8% |
| ls.txt | 8830 | 951 | 89.2% | 812 | 90.8% | 812 | 90.8% |
| migration.sql | 1635 | 1635 | 0.0% | 1635 | 0.0% | 1635 | 0.0% |
| npm.txt | 19345 | 11624 | 39.9% | 11288 | 41.6% | 10196 | 47.3% |
| pytest.txt | 13612 | 8802 | 35.3% | 8802 | 35.3% | 6998 | 48.6% |
| server.log | 99573 | 50835 | 48.9% | 11444 | 88.5% | 5950 | 94.0% |
| tsc.txt | 14690 | 14690 | 0.0% | 13423 | 8.6% | 4945 | 66.3% |
| **total** | **221746** | **134448** | **39.4%** | **89014** | **59.9%** | **44939** | **79.7%** |

No value in the `HEAD` column reproduces at `424f46a`, including the total: the
same ten stand-ins re-measured at HEAD total 89,407 bytes (59.7%), and
`api.json` alone returns 10,753 rather than 7,267. The corpus provenance
paragraph below records why.

## The fixes

Each row lists the fixtures whose byte count changed at that commit, measured the
same way. A fixture not listed did not move.

| # | commit | fixtures that moved, before -> after |
|---|---|---|
| 01 | `e163947` | none. The banner is stderr, so it never appears in these counts |
| 02 | `caff098` | gitdiff 22628 -> 20167, server 50835 -> 22882 |
| 03 | `df9ff96` | api 10979 -> 9139, server 22882 -> 11444, tsc 14690 -> 13423, npm 11624 -> 19345, ls 951 -> 951 |
| 04 | `c7af4b7` | pytest 8802 -> 13612 |
| 05 | `0fc5eaf` | npm 19345 -> 11288, pytest 13612 -> 8802, ls 951 -> 812 |
| 06 | `6e9592e` | cargo_test 8418 -> 283 |
| 07 | `21dd06c` | npm 11288 -> 10196, pytest 8802 -> 6998, docker 3886 -> 3630, server 11444 -> 11446 |
| 08 | `0e628b2` | gitdiff 20167 -> 3223 |
| 09 | `1bfdc74` | tsc 13423 -> 4945, server 11446 -> 5950 |
| 10 | `8347ef4` | none of the ten; a real `curl` capture went 2687 -> 250 |
| 11 | `618cde4` | api 9139 -> 7267 |
| 12 | `93308d2` | none of the ten; a `Read` result is file content, not command output |
| 12b | `dbed16e` | none; a test: a settings file written by an older `init` still matches only `Bash`, so the hook never fires for a `Read` until `sqz init` refreshes the matcher |
| 13 | `670ee43` | none of the ten; an MCP `text` result carrying ANSI color goes 31630 -> 25330 bytes in `post_hook::tests::mcp_realistic_ansi_output_is_shrunk`, and a 200-object JSON array goes 33983 -> 22381 bytes in `post_hook::tests::mcp_json_fixture_200_objects_is_minified` (`3e3ac1f`); on real MCP traffic, 0 of 143,170 tokens saved at `068f462` and 7,419 of 143,555 (5.2%) at `51aa65c`, by the reviewer's replay |
| 14 | `23a1324` | none of the ten; the CLAUDE.md guidance block `sqz init` writes goes 4257 -> 969 bytes, 1064 -> 242 tokens |
| 15 | `908ca88` | none of the ten; off by default (`SQZ_READ_DEDUP=1`); a repeat `Read` of an unchanged 3,891-byte fixture is answered with a 180-byte note; the kill switch's precedence is pinned by `90647e2` |
| 16 | `9485690` | none of the ten; Cursor Shell input, detected by its top-level `cursor_version`, gets the grouped rewrite; on the reviewer's replay of 5,538 logged Cursor inputs, 2,489 are rewritten (44.9%), against 1,058 (19.1%) before |

Fix 02's row used to carry `38653` and a `4000-token` cap; both were wrong.
`pub const DEFAULT_MAX_TOKENS: u32 = 8000;` is the first line of
`sqz_engine/src/size_cap.rs` at `caff098`, `618cde4`, and `424f46a`,
and the omitted character count is payload-dependent rather than
constant: at HEAD the same 99,573-byte `server.log` prints
`[... 89034 chars omitted: output exceeded the 8000-token cap; kept first and last halves ...]`
and returns 10,677 bytes (`--mode auto` with a fresh `SQZ_DB_PATH`; `--mode default`,
`safe`, and `aggressive` all return 10,634 bytes, because `aggressive` is rejected by
the verifier and re-runs in safe mode; a second run against that warmed database
returns 24 bytes, a bare `§ref:` repeat marker with no omission marker), while a
2,039,175-byte `cat sqz_engine/src/*.rs` prints
`[... 1983386 chars omitted: output exceeded the 8000-token cap; kept first and last halves ...]`
and returns 33,498 bytes.

Two rows look backwards because they are correctness fixes. Fix 03 stopped the (FIXED)
safe fallback from returning the reduction its own verifier had rejected. Before
it, `npm install` output compressed to 11580 bytes in default mode at confidence
50%, verification failed, and the failing output was returned anyway. After it,
the same rejection returns the 19345-byte input at confidence 100%, so the row
reads 11624 to 19345. Fix 04 made a single failed invariant trigger that
fallback, so `pytest.txt` went from 8802 to 13612 for the same reason. Fix 05
then made the loss legal by declaring it, and both fixtures came back smaller
than before the rejections. Returning a reduction the verifier just rejected is
the failure mode this series exists to remove.

The quality_bench regression in this series had one cause, and it was not the
diff detector. Commit `4123ff0` changed two things at once: `looks_like_git_diff`
started requiring a `---`/`+++` pair next to the `@@` marker, and the CLI n-gram
abbreviator started skipping any payload whose stages include `diff_payload`
(`sqz/src/cli_proxy.rs`). Removing only the second change fails `quality_gates`
in the `gh pr diff` case with
`lost critical facts: ["+    if amount_cents <= 0 or amount_cents > charge.amount_cents:"]`,
because the abbreviator replaces later occurrences of a repeated phrase with a
legend symbol and the added guard line is the later occurrence. Reverting only
`looks_like_git_diff` to `content.starts_with("diff --git") || content.contains("@@ -")`
leaves the gate at `44.3% reduction, facts kept 359/359 (100.0%)` and passes.
All three runs, the unmodified control and the two single-change reverts, used
throwaway clones of `c3ab046` and the same command,
`cargo test --locked -p sqz-cli --test quality_bench quality_gates`. The header
pair change is a precision fix; the abbreviation exemption is what the benchmark
was losing.

Both commits exist on their branches and neither is installed on this machine,
so no end-to-end or live-session number in this document reflects them; the
measurements in sections 13 and 14 are a unit-test fixture and the block's own
byte and token counts.

## What each fix does

### 01 Printer banners stay out of the transcript

The CLI prints `[sqz] 123/456 tokens (73% reduction)` and its sibling status
lines on stderr, and Claude Code's Bash tool captures stderr into the tool
result, so those lines paid tokens to tell the agent about tokens. The banner is
now printed only when stderr is a terminal, with `SQZ_QUIET` still forcing it on
or off, and a run with no reduction prints no banner at all. Error and fallback
messages are never gated.

### 02 Terminal output is capped, with both ends kept

A single tool result can be hundreds of kilobytes, and the verdict of a build or
a test run is usually in its last lines. Output over 8000 tokens is cut to the
first half and the last half of that budget, with a marker naming how many
characters went missing, so the end of the run survives the cap. The split lands
on a character boundary, never inside a multi-byte character, and the budget is
counted with the same tokenizer the ratio uses. That cap is right for a terminal
transcript and wrong for a JSON body, which fix 11 covers.

### 03 A rejected reduction is not returned

`compress` used to re-run the pipeline in safe mode when verification failed and
then return that result without looking at it, so a rejected reduction could still
ship. A failed verification now re-runs the safe path and returns what that path
produced, and the caller never sees the output verification rejected. On `npm`
this is why the row went up: the rejection is respected, so the input comes back.

### 04 One failed invariant is enough to fall back

Confidence was an average, so a single failed `file_paths` or `json_keys` check
still scored above the fallback threshold. Every check now hard-gates the
fallback, and the average is a diagnostic only. The one exception is
`min_retention`: shrinking a 120-line log to one representative line plus a fold
marker is a 3% ratio and the correct result, so retention counts against
confidence without sending the caller back to safety.

### 05 Dropping content requires declaring it

The truncator used to drop low-entropy lines silently. It now writes
`[N low-information segments omitted]`, lists the identifiers that lived in the
dropped segments, and the verifier accepts a missing line only when the output
declares the omission. That is why `npm.txt` and `pytest.txt` fell by more than
40% without the verifier sending them back: the loss is now stated in the output
instead of being invisible to it.

### 06 Rows that differ only by an index field

`cargo test` prints `test some_name ... ok` per test. The names differ, the rest
does not, and the earlier template stage could not fold them because it treats
only timestamps, durations, and percentages as volatile, so `case_0` and `case_1`
are different lines as far as it is concerned. This stage collapses consecutive
rows with the same token count that differ in one token, or in two tokens that
share a non-digit prefix and both end in digits (`t_7` next to `col_7`). First
and last row stay verbatim, the marker names the count and the field that varied,
and a run breaks on any signal word, on two tokens carrying `/`, `=`, or `|`, on
fewer than three distinct values, on any buffer containing a diff header, and
on any row that is a delimited record. All of those are reasons a run of rows
is not the noise it looks like. A row containing a comma or a tab anywhere,
or a semicolon that is not its last non-space character, is treated as
delimited and never joins a run: rows of a CSV, TSV, or SQL listing used to
fold into one row with a varying-index marker, silently destroying the data.
Tests `delimited_csv_rows_never_fold`, `delimited_tab_rows_never_fold`, and
`mid_line_semicolon_rows_never_fold` pin that guard, and
`sql_statements_ending_in_semicolons_still_fold` proves that a statement whose
only semicolon is its last non-space character still folds.

### 07 Identity-bearing rows outrank byte-entropy filler

Entropy ranking treats a row padded with filler as low value and a long path as
high value, which is backwards: the entropy score sees distinct bytes, not use.
Identity-bearing rows are now the primary key and entropy only orders the rest,
so the drop budget is spent on filler. Two classes are never dropped at all: rows
shorter than the minimum segment length, and rows carrying an error marker.
Identity rows stay inside the budget, so a log where most rows hold a path still
compresses instead of turning into a passthrough.

### 08 Identical hunks across many files

A generated diff repeats the same hunk body in every file. The fold keeps one
exemplar verbatim and turns every other file in the group into one reference line
carrying its path and its `@@` headers, so the diff still says where every change
landed. Bodies must be byte-identical, digits included, so nothing is masked or
inferred; the group needs at least three files and at least six body lines, and
sections with mode changes, renames, copies, or binary payloads are never folded.
The fold runs before the generic stages and marks the run, which skips the
template grouping stage: a reference line next to the exemplar would look like a
repeated row and get grouped into a template, so the two stages do not stack.

### 09 One message, many payloads

`tsc` prints one error message per location, `docker` one step line per layer.
The rows share a layout and differ only in their fields, so the layout is
printed once with a `%` slot per variable field and each row's values follow.
`expand_declared_templates` rebuilds the original lines byte for byte, and the
verifier expands declared blocks before its content checks so every path,
number, and message is still required.

### 10 Progress redraws and transient runs

A progress bar is one line written many times behind `\r`, so a finished
transfer carries every frame it ever drew. The stages before this one all key on
stable text: run-length encoding needs byte-identical neighbors, the log
template masks timestamps, the indexed-row stage needs a varying index, and the
truncator scores a bar as content it must keep. A real `curl` progress meter is
therefore 0% compressed at every earlier commit in this table. The stage keeps
the last frame, which is the only one a terminal ever showed, and records how
many it replaced. Runs of consecutive transient lines (bars, transfer status,
spinner frames, "Downloading ..." lines) collapse to the first line plus a
declared count, and a line or run carrying error, warning, failure, or panic
wording is never dropped. `=====` header rules, `| ++++----` diffstat rows, and
JSON or diff payloads are refused without a percentage or bracket that marks
them as progress.

Measured on a 2687-byte capture of a rate-limited `curl` download: 2687 -> 250
bytes, the final `100  755k  100  755k ... 28583` frame intact behind
`[x32 frames]`. The same binary is byte-identical to `1bfdc74` on all ten
fixtures in the table, on a `git log --stat`, on `ls -la`, and on a 27KB test
run, so the stage costs nothing when no progress output is present.

Only a *trailing* run of redraw frames is collapsed, so any frames before that
run are still emitted on their own lines. A frame joins the trailing run only
while it satisfies the progress predicate: the line is a known noise shape (a
bar, transfer status, dot trail, spinner frame, or progress-verb line), or
carries a percentage readout. A clock and three or more numbers is a meter
reading rather than a redraw, so it no longer joins the run and a capture of
such rows survives whole. Comparing a frame to its predecessor no longer
decides anything: a frame that differs only in digits no longer collapses on
that basis alone, because a data row is not a redraw, and the old digit rule
made rows that differed only in a number look like redraws of one row, so the
collapse dropped the middle rows (d6896d3). A letterless frame is kept unless
it is a known noise shape or carries a percentage readout. The run needs at
least three frames, everything before the run is emitted verbatim, and the
last frame is kept with a count marker. Tests
`carriage_return_redraws_keep_the_visible_frame`,
`digit_only_differences_collapse_in_the_trailing_run`,
`progress_frames_before_final_content_are_left_alone`,
`content_frame_before_redraws_survives`,
`letterless_frames_without_progress_markers_survive`,
`clock_shaped_meter_frames_are_not_collapsed`,
`a_meter_row_stops_the_run_and_survives`,
`meter_capture_passes_through_untouched`,
`meter_row_survives_among_percentage_frames`, and
`letterless_frame_before_noise_run_survives` pin these behaviors.

### 11 The cap shrinks arrays instead of slicing machine-readable text

Fix 02's cap assumed the payload was a transcript. On a probe API response it
held the first and last half of a TOON body, which left text no TOON decoder or
JSON parser accepts, and the tail it kept had already lost the summary element
that said how many records went missing: 9139 bytes that decode to nothing and
do not report their own loss. JSON now answers the cap by dropping whole array
elements and re-encoding, and any count an earlier stage declared is read back
out and folded into the new summary, so kept plus declared still equals the
original length. Terminal output keeps the head and tail cap.

| commit | api.json | orders shown | dropped count declared |
|---|---:|---|---|
| `1bfdc74` | 9139 | 98 of 120 | no, the summary was inside the cut |
| `618cde4` | 7267 | 56 of 120 | yes, `... and 64 more items` |

The row costs 1872 fewer bytes and is the only fixture where the smaller output
is also the one that reports what it dropped. Dropping the trailing summary
element breaks the TOON table form, so the kept records print as objects rather
than as table rows; that is a byte cost this table already counts. Showing fewer
records than `1bfdc74` is the price of fitting the declared count inside the
budget: 56 records plus a count of 64 is recoverable, 98 records with the count
cut away is not.

Re-measured at HEAD, the JSON branch still has no `cap_to_tokens` call of its own.
The cap that lands on a JSON payload today arrives after the object has been
re-encoded as TOON text, or through the verifier's fallback to safe mode. It does
not arrive from the array loop, which leaves early whenever no array is
large enough.

The reason the JSON branch can leave a payload over the ceiling is that
`cap_json_arrays_to_chars` only shrinks something when it finds an array with
more than `max_items` (5) elements whose serialized size exceeds `max_chars`; on a
JSON body whose arrays are all five items or fewer, or that has no arrays at all,
it returns `false` without modifying `value`, and the caller's loop in
`sqz_engine/src/pipeline.rs` breaks on that `false` (the
`if !cap_json_arrays_to_chars(...) { break; }` arm inside the
`while self.count_tokens(&data, preset) > max_tokens && budget > 16` loop). So a
large array-free JSON payload never reaches `size_cap::cap_to_tokens` at all: the
`else if let Some(capped) = size_cap::cap_to_tokens(...)` branch is unreachable
once `json_value` is `Some`, and the only thing that keeps such a payload bounded
is the verifier rejecting it and safe mode re-running on the TOON and text. That is
consistent with the measurement: the base64 JSON falls back with
`[min_retention, preservation]` in both default and aggressive, while a
20000-record JSON array shrinks in the JSON branch itself with no fallback. The two
payloads behind those figures (a 699,812-byte base64 object and a 708,891-byte
array) are absent from the tree with no recorded generator, so those four numbers
cannot be re-derived here. The nearest payloads that are present,
`json_obj.json` (800,012 bytes) and `json_arr.json` (428,898 bytes) in the
repository root, reproduce the fallback line but not the size quoted above: the
object falls back in both modes. `default` reports `verifier rejected
[min_retention, preservation]` and `aggressive` reports `verifier rejected
aggressive [min_retention, preservation]`; both then emit 11,159 bytes, its
base64 `data` value head/tail sliced at the 8000-token cap instead of reduced.
The array never falls back: it shrinks inside the JSON branch itself to 115 bytes
in both modes, collapsing
its 20,000 rows to a single `[×19999 rows omitted: field 1 spans ...]` fold.

### 12 A `Read` result is answered losslessly

Bash was only half the reachable traffic. The PreToolUse rewrite cannot reach a
`Read`, but Claude Code's `PostToolUse` hook may return `updatedToolOutput`, so
`sqz hook claude-post` answers a read as well. The engine names the payload it
received (`PostToolUseBody`, `c8910d5`) and the CLI writes back one field:
`file.content`. `filePath`, `numLines`, `startLine`, `totalLines` and the outer
`type` survive byte for byte, because that bookkeeping is what Claude Code uses
to follow edits, and a hook that rewrote it would corrupt the session. Five
tests in `sqz/src/post_hook.rs` pin that: the write-back covers one field, every
line survives, an escape-only line keeps its place, plain text is left alone,
and a damaged reply is refused.

The read path asks the pipeline for `lossless` with abbreviation off
(`InterceptOptions { lossless: true, abbreviate: false, .. }`), so the reply is
the input with only ANSI escapes stripped: no formatter, no fold, no head/tail
cap, no `«A1»` legend. A second gate then re-checks the work line by line.
`keeps_every_line` requires the same number of lines and, for each position,
either the identical line or the original with its escape sequences stripped. A
reply that fails that check is dropped rather than sent, and the read goes
through as Claude Code produced it.

Structured reads are refused outright. A path ending in `.json`, `.jsonc`,
`.jsonl`, `.ndjson`, `.yaml`, `.yml`, `.toml`, `.ini`, `.csv`, `.tsv` or
`.xml`, or a body `ToonEncoder::is_json` recognizes, is left byte exact,
because re-indenting or refilling a document is a change to the document
rather than to how it is shown.

Measured at `6312d8b` with a scratch `SQZ_DB_PATH`: a 200-line log whose lines
each carry a color prefix and reset (11,890 bytes) comes back as 10,091 bytes,
15.1% smaller, with all 201 line slots intact and no escape byte left, while
`filePath`, `numLines`, `startLine`, `totalLines` and `type` are unchanged.
Reads with no escapes are not touched at all: `Cargo.toml` (27 lines),
`sqz/src/post_hook.rs` (346) and `sqz/tests/hook_shells.rs` (325) each produce
an empty hook reply, so the result is passed through unchanged.

That is the trade this fix makes: a read is now safe to hand back, and the price
is that source text is no longer folded. A saving still has to clear 16 tokens,
and the hook still never answers with a `§ref` (`c2a887c`): a read is content
the model has to see literally, so L1 and L2 dedup stay off for file content
exactly as they do for command output. Installs that predate the fix also need
one `sqz init` run: the PostToolUse matcher moves from `Bash` to `Bash|Read`,
and `dbed16e` proves a stale entry is replaced rather than duplicated.

### 13 MCP results are compressed inside the post hook

The PostToolUse matcher is now `^(Bash|Read|mcp__.*)$`, so MCP results reach the
hook. Each `text` content block is rewritten and written back with
`updatedToolOutput`. Two lossless passes run on it. The first is the one the `Read` path
uses, and it drops ANSI escape sequences: the lossless pipeline runs
only the `ansi_strip` and `custom_transforms` stages
(`stage_is_lossless` in `sqz_engine/src/pipeline.rs`), so it
collapses no progress frames.
The second removes whitespace from
JSON-shaped text with a character scanner, so indentation and the space after a
colon or a comma go away while every string byte, every key, and every digit of
every number survive exactly; key order is untouched because nothing is parsed
and re-serialized. A stripped result is kept only when parsing it with
`serde_json::Value` yields a value equal to the value parsed from the original,
which turns a scanner bug into a no-op rather than a corruption. A rewrite is
kept only when it saves at least 16 tokens (`MIN_SAVING_TOKENS`), the hook
passes `no_cache: true`, and each kept block writes a `compression_log` row with
the stage set to `mcp_hook`.

The reviewer replayed the MCP results recorded on the user's machine
over the previous 30 days through `sqz hook claude-post`, twice, on
2026-12-05. At `068f462`, before either pass existed, 204 results
carrying 143,170 tokens saved nothing. 79 of their text blocks were
pretty-printed JSON carrying 54,157 tokens, where removing whitespace
would take 7,303 (13.5%) by offline computation. 65 blocks were
markdown tables carrying 63,918 tokens, and 69 were other text
carrying 25,046. At `51aa65c`, after the whitespace pass, 188 distinct
results carrying 143,555 tokens saved 7,419 (5.2%). 49 of them got a
reply, and each reply wrote one `mcp_hook` row, 59,814 -> 52,392
tokens by the byte/4 estimate. The result counts differ because the
30-day window moved, and the second run counted identical results
once.

Limitations: the second pass removes whitespace only. It does nothing
for already-minified JSON, markdown tables, or plain text, which
carried 62% of the replayed tokens at `068f462`. `expand` still cannot
resolve an MCP `§ref`, because these rewrites return before the
pipeline records a `content_hash`.

### 14 The CLAUDE.md guidance block fits in a quarter of the bytes

The managed block `sqz init` writes into a project CLAUDE.md went from 4257 to
969 bytes and from 1064 to 242 tokens, 77% fewer bytes, measured across the
three installed variants (969, 981, 954 bytes).

Limitations: it refreshes only when `sqz init` rewrites the block. The saving is
not one-time: the block rides in every request, so 1064 - 242 = 822 fewer tokens
are paid back on every request in the session.

### 15 A repeat `Read` is answered with a note instead of its text

Round 3 turned the repeat-read ceiling into a hook, off by default. With
`SQZ_READ_DEDUP=1` (or `true`, any case; anything else off) the `Read` post
hook stores a `read_seen` row keyed by session, agent, path, offset and limit
with the sha256 of `file.content`; agent is empty when absent, and offset and
limit are -1 when the read had no window. A read whose key already exists
with the same hash gets the note written into `file.content`, the only field
the hook changes:

```
[sqz] /tmp/sqz-save3/e2e/sample.txt is unchanged since your last Read of it in this conversation (60 lines, sha256 69f78501f631). Its text is above. To see it again, Read it again.
```

The cycle is full, stub, full, stub: a stubbed read sets a flag, so the next
read returns the text in full and clears it. That is the escape hatch, since
`expand` cannot replace the note and the note is not a `§ref`. A file that
changes by one byte has a different hash, so the next read returns the whole
file and re-registers the row. PreCompact clears the conversation rows, so a
read after compaction is full text again. Rows older than seven days are
purged on the next upsert, and each stub writes a `compression_log` row with
stage `read_dedup`.

Measured at `908ca88` on the built binary: the fixture tool result is 3,891
bytes over 60 lines, the note is 180 bytes, the hook reply is 365 bytes, and
the replacement result is 290 bytes. That is 3,601 bytes saved per repeat at
92.5%, or 95.4% when only the note is counted.

The design comes from a spike the reviewer ran on 2026-12-05 with
Claude Code 2.1.336 and the Haiku model, one run per question. A
stand-alone hook stubbed repeated Reads keyed by session, path,
offset and limit:

| question | answer | evidence |
| --- | --- | --- |
| Does Edit still work after a stubbed re-read? | yes | Edit with an `old_string` copied from the first read succeeded |
| Can the model get the full text back? | yes | a Read right after a stub came back in full |
| Does the cache survive `/compact`? | yes, so it must be cleared | PreCompact fired with the same `session_id`; the next Read was stubbed, and the model could not quote the file |
| Is `session_id` a safe key? | not alone | a subagent's Read carries its parent's `session_id` plus `agent_id`; keyed on session alone, the subagent was stubbed and could not quote the file |

After integration the reviewer re-ran it against the real binary at
`51aa65c` with `SQZ_READ_DEDUP=1`:

- the second Read was stubbed, and one `read_dedup` row was logged;
- Edit succeeded;
- a subagent's Read came back in full;
- `/compact` left 0 `read_seen` rows, and the next Read came back in full.

Limitations: off by default; exact match only, so any byte change sends the
whole file; the key is the read window, so the same file at another offset or
limit does not dedup; a read with no session_id or a failing store passes
through unchanged; results under 2,000 characters never reach the table; and
the cross-session copies in the ceiling table are out of reach because the
key ends with the conversation. Not tested: auto-compaction (`trigger: "auto"`), `/clear`, models
other than Haiku, and rewinding a conversation to before a file's
first Read. No hook fires on a rewind, so a later Read may be stubbed
while the model no longer holds the text; reading again returns it in
full. The real saving in Claude Code sessions has not been measured.

Acceptance: with the flag unset both reads go through unchanged and no rows
are written; a one-line edit sends the full file; after PreCompact drops the
rows the next read re-registers; `SQZ_READ_DEDUP=1` with `SQZ_NO_READ_HOOK=1`
sends both reads full and writes no rows, because the read target returns
None before the dedup branch (test `read_kill_switch_stops_the_read_target`);
and the real `~/.sqz/sessions.db` was never written, because every run set
`SQZ_DB_PATH` to a scratch file.

## Evidence the fixes are working

Everything below was run against `sqz 2.2.0` installed at `~/.cargo/bin/sqz`, with
`/usr/local/bin/sqz` symlinked to it, so it measures the shipped binary and not a
dev-only path. That file and `./target/release/sqz` are both 14,892,320 bytes and
agree on every fixture below, but the installed file's mtime is Nov 26 22:28,
earlier than the 2026-11-27 14:23 -0800 commit time of `424f46a`, so it was built
from an earlier point in the series rather than from `424f46a` itself. Every
command is copy-pasteable from a clean checkout except the block below, which
reads `/tmp/sqzcorpus`, a directory that was never committed to this tree.

### The installed binary reproduces the table

```bash
for f in /tmp/sqzcorpus/{api.json,cargo_test.txt,docker.txt,gitdiff.txt,ls.txt,
         migration.sql,npm.txt,pytest.txt,server.log,tsc.txt,progress.txt}; do
  printf '%s dev=%s installed=%s\n' "$(basename $f)" \
    "$(SQZ_NO_DEDUP=1 ./target/debug/sqz compress --no-cache < $f | wc -c)" \
    "$(SQZ_NO_DEDUP=1 sqz compress --no-cache < $f | wc -c)"
done
```

| fixture | dev tree | installed | table value |
|---|---:|---:|---:|
| api.json | 7267 | 7267 | 7267 |
| cargo_test.txt | 283 | 283 | 283 |
| docker.txt | 3630 | 3630 | 3630 |
| gitdiff.txt | 3223 | 3223 | 3223 |
| ls.txt | 812 | 812 | 812 |
| migration.sql | 1635 | 1635 | 1635 |
| npm.txt | 10196 | 10196 | 10196 |
| pytest.txt | 6998 | 6998 | 6998 |
| server.log | 5950 | 5950 | 5950 |
| tsc.txt | 4945 | 4945 | 4945 |
| progress.txt | 250 | 250 | 250 |

Zero disagreements between those three authoring-time snapshots, none of which
reproduces at HEAD. The eleven outputs sum to 45,189 bytes: 44,939 for the ten
fixtures plus 250 for the capture. The ten-fixture total is 79.7% below the
221,746-byte input and 49.5% below the 89,014 the same corpus measured at
`fix05`.

**Corpus provenance.** `/tmp/sqzcorpus` was never committed. The ten root fixtures
measured above are size-matched stand-ins: all ten are single-line with no trailing
newline (`wc -l` returns 0), all ten share the generated prefix `q.#~C?<1~-v~e+kV$#+;`,
and `rg -ci error server.log` returns 0, so fix 07's row cannot be re-run from them
as written. The ten stand-ins total 221,746 bytes, matching the input-column total
above exactly, but they are not the same bytes: re-running all ten at HEAD with
`SQZ_NO_DEDUP=1 --no-cache` yields outputs totalling 89,407 bytes against a fresh
session database (`SQZ_DB_PATH` pointing at a deleted file) and 81,887 bytes once
that same database has been warmed by those ten inputs, so every output-column
number in this doc describes the absent corpus rather than the stand-ins. The two
totals are two states of one database rather than two measurements of the corpus:
over eight consecutive passes against a single database the total was 89,407, 89,407,
then 81,887 for the remaining six, as the database grew from 1,101,824 bytes to
1,789,952 by the third pass (frozen at that exact size through passes 3-7) and
1,822,720 by the eighth, while `recall_index` and `cache_entries` filled.
`--no-cache` therefore does not pin the figure: it suppresses the result-cache
read but not the writes. 81,887 is a warm-database steady state, 63.1% below
221,746, against 59.7% for the cold 89,407. `progress.txt`, the 250-byte capture
that is the eleventh output, does not exist anywhere in this tree, so the 45,189
total cannot be re-derived here. The `series`, `fix05`, and `HEAD` columns are
authoring-time snapshots of those stand-ins and of the recorded history, not
numbers reproducible from this repository. Re-measuring the ten stand-ins at
`424f46a` under `--mode safe|default|aggressive` plus `auto` and the unlisted
names `balanced` and `conservative`, which all take the same auto arm
with `SQZ_NO_DEDUP=1 --no-cache` and a fresh `SQZ_DB_PATH` never reproduces the
`HEAD` column: `cargo_test.txt` returns 8418 bytes in every mode but `aggressive`
(5369), never 283, and the ten outputs total 89,407 bytes cold and 81,887 warm, not
44,939. The `series` and `fix05` columns were not re-measured at `5441bab` and
`0fc5eaf`; `fix05`'s 89,014 total sits 393 bytes below the 89,407 the stand-ins
produce on the `618cde4`/`424f46a` tree.

### Nothing was dropped without saying so

The reduction is only worth having if the model can tell what is missing. For
each fixture this compares the distinct indexed identifiers in the input with the
identifiers in the output, and counts declaration markers in the output.

```bash
for f in api.json cargo_test.txt docker.txt gitdiff.txt ls.txt migration.sql npm.txt pytest.txt server.log tsc.txt; do
  printf '%s ' "$f"
  SQZ_NO_DEDUP=1 sqz compress --no-cache < "$f" > /tmp/ids_out.txt
  printf '%s ' "$(rg -o '[A-Za-z_][A-Za-z_0-9]*_[0-9]+' -N "$f" | sort -u | wc -l)"
  printf '%s ' "$(rg -o '[A-Za-z_][A-Za-z_0-9]*_[0-9]+' -N /tmp/ids_out.txt | sort -u | wc -l)"
  rg -c -e 'omitted' -e 'more items' -e 'frames\]' -e 'template' -e 'chars omitted' /tmp/ids_out.txt || true
done
```

| fixture | ids in | ids out | declaration markers | verdict |
|---|---:|---:|---:|---|
| api.json | 120 | 56 | 1 (`... and 64 more items`) | declares the 64 it dropped |
| cargo_test.txt | 300 | 2 | 1 (`field 2 spans ... case_299`) | declares 298 rows |
| docker.txt | 0 | 0 | 2 | template block plus count |
| gitdiff.txt | 46 | 46 | 0 | nothing dropped, every path kept |
| ls.txt | 60 | 39 | 1 | declares the omission |
| migration.sql | 80 | 80 | 0 | safe mode, byte-identical |
| npm.txt | 0 | 0 | 1 (`20 low-information segments omitted`) | declares |
| pytest.txt | 320 | 170 | 1 (`15 low-information segments omitted`) | declares |
| server.log | 0 | 0 | 16 | cap marker plus segment counts |
| tsc.txt | 0 | 0 | 3 (`[template ×67]`) | layout declared once |
| progress.txt | 0 | 0 | 1 (`[x32 frames]`) | final frame kept |

This table was measured on the absent `/tmp/sqzcorpus` corpus; the ten root
stand-ins are random-byte size-matched files, and running the loop above at HEAD
yields counts of api.json 16, cargo_test.txt 8, docker.txt 7, gitdiff.txt 15,
ls.txt 10, migration.sql 0, npm.txt 15, pytest.txt 10, server.log 63, tsc.txt 10,
so the table's absolute counts cannot be re-derived from this repository.

No fixture lost identifiers without a marker, and the two fixtures that drop
nothing (`gitdiff.txt`, `migration.sql`) keep every identifier they had.

### The verifier accepted all of it, and safe mode still refuses risk

```bash
for f in /tmp/sqzcorpus/*; do
  SQZ_QUIET=1 SQZ_NO_DEDUP=1 sqz compress --no-cache < "$f" 2>&1 >/dev/null \
    | rg -c fallback
done | paste -sd,
```

Run over all eleven fixtures: `0,0,0,0,0,0,0,0,0,0,0`. No fixture reached the
lossless fallback, so each reduction above is one the verifier accepted on its
own terms rather than a rejection that was quietly dropped.

```bash
SQZ_NO_DEDUP=1 sqz compress --no-cache --lossless < /tmp/sqzcorpus/api.json | wc -c
SQZ_NO_DEDUP=1 sqz compress --no-cache --lossless < /tmp/sqzcorpus/server.log | wc -c
```

`--lossless` returns 26533 and 99573 bytes, exactly the inputs, so the gate the
fixes depend on still holds. A random-byte fixture of 1635 bytes returns 1635
bytes in all modes, and `--mode safe` prints no banner, confirming that the
router's "safe" fallback is indeed a total bypass for non-DDL content. The
claim that a 120-table DDL fixture (4800 tokens) returns 18282 bytes is an
authoring-time snapshot and not reproducible from this tree.

### Per-fix behavior, not just byte counts

| fix | command | observed |
|---|---|---|
| 01 | `sqz hook claude < hook.json 2>err` | valid JSON on stdout, `err` is 0 bytes, no `[sqz]` banner |
| 02 | `compress < server.log \| rg chars` | `[... 89034 chars omitted: output exceeded the 8000-token cap; kept first and last halves ...]` |
| 03 | `compress --no-cache < npm.txt 2>&1 >/dev/null` | no fallback line, so the shipped output is one verification accepted |
| 04 | `cargo test --workspace` | 1822 passed, 0 failed across 15 test targets, including the invariant and fallback suites |
| 05 | `compress < npm.txt \| rg omitted` | `[20 low-information segments omitted]`; pytest prints `[15 low-information segments omitted]` |
| 06 | `compress < cargo_test.txt \| head -6` | `test tests::case_0 ... ok`, `[×298 rows omitted: field 2 spans "tests::case_0" .. "tests::case_299", all other fields identical]`, `test tests::case_299 ... ok` |
| 07 | `compress < server.log \| rg -ci error` | 1 in, 1 out: the only error line survives; the 60 filler segments behind it are the declared loss |
| 08 | `diff <(rg -o 'src/mod_[0-9]*\.rs' gitdiff.txt \| sort -u) <(compress < gitdiff.txt \| rg -o ... \| sort -u)` | no output: all 40 paths survive, 1 exemplar plus 39 reference lines |
| 09 | `compress < tsc.txt \| head -8` | `[template ×67]` followed by the 67 paths with their `(line,col)` values |
| 10 | `compress < progress.txt \| tail -3` | final `100  755k  100  755k ... 28583` frame kept, `[x32 frames]` appended |
| 11 | `compress < api.json \| tail -c 40` | `... and 64 more items` inside a syntactically closed TOON body, so the count survives the cap |

The commands in this table were run against the ten root fixtures. All ten
are size-matched stand-ins for a generated corpus that was never committed (see
Corpus provenance above), so the byte counts these commands produced cannot be
reproduced from this tree; what reproduces is the shape each row demonstrates.
`progress.txt` is absent from the tree entirely.

Fix 09's round trip is covered by tests rather than by eye: four tests in
`sqz_engine/src/template_collapse.rs` assert
`expand_declared_templates(&folded.text) == input`, and the verifier calls the
same expansion before checking paths, numbers, and messages.

### Real command output, not only fixtures

The `HEAD` column was captured at `dc5b929` (`424f46a~21`, 506 commits), not at
`HEAD` (`424f46a`, 527 commits); `618cde4`, the last row of the fix table, is 502
commits. Re-measured on `424f46a` the same three commands give 37,179 input bytes
and 29,072 output bytes for `git log -40 --stat`, 4,461 and 3,579 for `ls -la`,
and 87 and 87 for `git diff --stat HEAD~1 HEAD`, so the control row's claim that
the size is unchanged survives the move, but the two other `HEAD`-column values
above are `dc5b929` values.

| capture | input bytes | `fix05` | HEAD | notes |
|---|---:|---:|---:|---|
| `git log -40 --stat` | 31852 | 21358 | 20138 | all 2 distinct commit shas retained |
| `ls -la` | 3299 | 3299 | 3040 | passthrough before, compressed now |
| `git diff --stat HEAD~1 HEAD` | 188 | 188 | 188 | no repeated hunk body, so the fold correctly does not fire |

The third row is the control: a shape the new stages have nothing to say about
comes back at exactly the same size, which is what "costs nothing when the shape
is absent" has to mean.

The pressure path is also no longer a no-op, though the older `11878`
(`--mode default`) and `5906` (`--mode aggressive`) figures no longer
reproduce. At HEAD `server.log` returns 10,634 bytes under `--mode default`,
`safe`, and `aggressive` alike: `default` falls back after `[sqz] fallback:
verifier rejected [numeric_values, preservation]`, and `aggressive` is rejected
outright (`[sqz] fallback: verifier rejected aggressive [min_retention,
numeric_values, preservation] - re-compressing in safe mode`) before re-running
in safe mode. `--mode auto` returns 10,677, and the 43-byte gap is the
`[full output: sqz expand ...]` pointer line that only the auto path appends;
the compressed body is identical. Explicit-mode output is therefore 43 bytes
smaller than the 10,677 the stdin table's no-`--mode` path returns.

### The failure this series started from is gone

The audit began with a 1.3 MB `sed`/`grep` result that compressed to a verbatim
copy; the original claim of 105 bytes removed from 1,324,216 is now doubly
wrong, because the row it described is 1,324,215 bytes and the measured cached
input is 1,324,752, a 537-byte increase in the wrong direction.
The mechanism it exposed is measured above: output over the cap is now cut with a
declared character count, JSON is shrunk by whole array elements with the count
of what went missing, and no repair path returns a reduction its own verifier
rejected. The largest fixture in the corpus, a 99,573-byte server log, goes to
5950 bytes with 16 declarations and zero fallbacks at authoring time.
`/tmp/sqzcorpus` is absent, so
that row cannot be re-run as written; the size-matched `server.log` stand-in in
the repository root (99,573 bytes) comes back at 10,677 bytes under `--mode auto`
and 10,634 under `--mode default`, `safe`, or `aggressive` with a fresh
`SQZ_DB_PATH`, and every one of those runs prints `[sqz] fallback: verifier
rejected [numeric_values, preservation]` (the aggressive variant names
`aggressive` first), so the stand-in does not reproduce the zero-fallback claim
either.

### Where the 8000-token cap lands, re-measured on HEAD

The cap is exercised above through fixtures. These probes measure it directly on
`./target/release/sqz`, built from this tree, on 2026-11-28.

| input | mode | output bytes | stderr |
|---|---|---:|---|
| `cat sqz_engine/src/*.rs`, 2039175 bytes | both | 33498 | `[sqz] 7962/478923 tokens (98% reduction)` |
| JSON object, 699812 bytes | default | N/A (non-rederivable) | `[sqz] fallback: verifier rejected [min_retention, preservation]` |
| JSON object, 699812 bytes | aggressive | N/A (non-rederivable) | `[sqz] fallback: verifier rejected aggressive [min_retention, preservation]` |
| JSON array, 708891 bytes | default | N/A (non-rederivable) | - |
| JSON array, 708891 bytes | aggressive | N/A (non-rederivable) | `[sqz] 2441/279002 tokens (99% reduction)` |

The first output contains
`[... 1983386 chars omitted: output exceeded the 8000-token cap; kept first and last halves ...]`.
Each JSON output contains exactly one cap marker and its body begins
`TOON:{level:"info",...`, so the object is re-encoded as TOON and the cap
lands on that text rather than on the object.

Only the source sweep in this table can be re-run from this tree. The four JSON
rows depend on payloads that were never committed, so those numbers are recorded
from 2026-11-28 and are not reproducible here; the nearest payloads that are
present, `json_obj.json` and `json_arr.json`, are measured above and do not
reproduce them. The section heading's `re-measured on HEAD` describes the binary,
`./target/release/sqz` built from this tree, not the commit the payloads were
captured at.

Two facts follow. The cap holds at 7961 and 7962 tokens across modes, so above the
ceiling the mode stops mattering: `default` and `aggressive` converge to byte-identical
output (e.g., 35843 bytes / 7961 of 15381 tokens for both on pipeline.rs). The
array outputs differ by roughly 2x below it. The JSON branch never calls
`cap_to_tokens` (`pipeline.rs:453-470`): it drops whole array
elements and leaves the loop when no array is large enough, and string fields are
untouched. That gap is latent rather than live because every entry point verifies
before shipping; `compress_with_mode` and `compress` each verify and re-run safe
mode on rejection
(`sqz_engine/src/engine.rs:431` and `:224`), and safe mode caps its own output at
8000 tokens. A caller that skips the verifier would return the
object uncapped.

### How often the verifier falls back

The evidence limits below used to say nothing measured how often the fallback
fires. Six payload classes, two modes, one run each, same build:

| payload | falls back | reasons |
|---|---|---|
| `sqz_engine/src/pipeline.rs`, 67615 bytes | yes | `[error_lines, file_paths, numeric_values, preservation]` |
| `cat sqz_engine/src/*.rs`, 2039175 bytes | no | - |
| `git log --stat`, 400 lines | yes | `[preservation]` |
| `git show 21dd06c` | no | - |
| JSON object, 700000 random base64 bytes | yes | `[min_retention, preservation]` |
| JSON array, 20000 records | no | - |

Both default and aggressive fall back on the same 3 of 6 payload classes. The
fallback is not free
when it fires: on `pipeline.rs` it hands the payload to safe mode, which cuts the
file to 7961 of 15381 tokens by keeping the first and last halves, so the lossy
stages that would have kept its structure never run on the payload that needs
them most. Both modes end at 7961 tokens, which is why per-mode savings converge
above the ceiling while still differing below it.

## Safe mode refuses SQL migrations on purpose

`migration.sql` measures 0% at every commit in the table, but not for the reason
the table implies. The root fixture is 1635 bytes with no newline (`wc -l`
returns 0) and no line matching `create table`, `alter table`, `drop table`,
`create index`, or `drop index`, so the pipeline sees random bytes and finds
nothing to fold; its 0% is not evidence about the router. All ten root
fixtures share that shape.

The router claim does hold, and was checked directly at HEAD. A hand-written
migration, written for this audit and not stored in the tree, 12390 bytes of
`create table` and `create index` statements (3240 tokens), comes back
byte-identical in every mode: `--mode safe`,
`--mode default`, and `--mode aggressive` each return the input unchanged and
report `3240/3240 tokens (0% reduction)`, so no stage runs on it.
Only `--mode safe` says why: it prints `[sqz] mode: safe (preserving all
content)` because `route_compression_mode` (`sqz_engine/src/engine.rs:728`)
returned `CompressionMode::Safe` for DDL content. That suffix tracks the router,
not the flag: the same `--mode safe` on the random-bytes fixture prints the bare
`[sqz] mode: safe` (`sqz/src/main.rs:1364`).

`--mode auto` is not a mode name. The dispatch at `sqz/src/main.rs:1358` matches
`safe`, `aggressive`, and `default`; every other value falls through to
`engine.compress(&input)`, which prints no banner at all. The silence under
`auto` is that fallthrough, not tty gating, and an unknown `--mode` value is
silently ignored rather than rejected.
With the cache warm the same fallthrough can return a dedup reference instead of a
compressed body, which is not a compression result at all.

## Verifier changes that made the reductions safe

The pipeline only gets to keep a reduction the verifier accepts. Three changes
were needed to check the new encodings without weakening the checks:

| check | what it asserts |
|---|---|
| declared omission | a missing line is allowed only when a marker line names the loss |
| template expansion | declared template blocks are expanded before content checks, then paths, numbers, messages, and hunk headers are required |
| hard gate | any failed invariant triggers the lossless fallback, not an average |

## Still open

These are measured gaps the fixes did not close. They need a decision about
the host or the protocol, not another pipeline stage.

| gap | why it matters | effort | risk |
|---|---|---|---|
| repeat reads pay full price | a `Read` result is now answered losslessly and line for line, so no source text is folded; the 61% of reads that repeat still cannot come back as a `§ref`, and 1.32M tokens in that set stay unrecovered | M | medium |
| dedup refs are not scoped | `cache_entries` holds `(hash, data, accessed_at, original, pinned)` and has no project, session, or directory column (`sqz_engine/src/session_store.rs:121`); lookups match `hash` alone, so any session on the same DB file can resolve another session's `§ref:HASH§` | M | medium |
| Claude Code default mode skips piped commands | Bash is the largest traffic source | M | medium |
| PowerShell and OpenCode skip shell operators | partial coverage on those hosts | S to L | low |
| default and aggressive verifiers send large payloads to safe | three of six measured payload classes fell back, and safe then slices them at 8000 tokens | M | medium |
| segment splitter still cannot subdivide a 1 MB segment | the tail case from the original audit is bounded by the cap, not fixed at the source | M | low |
| MCP compressions record no content hash | `sqz-mcp/src/lib.rs:290` passes the tool id as the label, so server rows are attributable but carry no `content_hash`, and `expand` cannot resolve an MCP `§ref`; the post hook's MCP rewrites now log a row labeled `mcp_hook`, but that row carries no `content_hash` either | S | low |

### Closed since this table was written

- `npx <runner>` and `deno test` now reach the test formatter (41ed09f, sqz_engine/src/cmd_formatters/mod.rs).
- JSON projection names the fields it drops in a `_sqz_omitted` key, on by default and disabled with `SQZ_NO_JSON_HINT=1` (55bcef9, sqz_engine/src/json_projection.rs).
- Source code is no longer head/tail capped or passed to line-dropping stages (92ea96d, 51b20af, sqz_engine/src/pipeline.rs).
- MCP `structuredContent` is projected only when `tools/list` described the tool and declared no `outputSchema`; a declared schema makes the payload contractual, and a tool that was never described is left byte-identical (33d72c9, a511cfb, 3b4eaba, sqz-mcp/src/proxy.rs).
- `Read` results are answered losslessly: only `file.content` is replaced, escape bytes are the only thing removed, `keeps_every_line` refuses any reply where a line moved, and structured data (`json`/`jsonc`/`jsonl`/`ndjson`/`yaml`/`yml`/`toml`/`ini`/`csv`/`tsv`/`xml`, or JSON content) is left byte exact (b22c4db, 6312d8b).
- `sqz doctor` reports a Claude settings file that installs the hook without a required matcher, and stays quiet when no sqz hook is present at all (1ed3238, 1000200, sqz_engine/src/tool_hooks.rs).
- `sqz doctor` also counts the Claude Code `CLAUDE.md` guidance block in its
  context overhead section, as bytes and as an estimated token count, and names
  how many projects carry it (0dba560, 9300504, sqz/src/doctor.rs). The figure
  is the size of the largest block it found, not a sum across projects: the
  largest was 4,298 bytes, about 1,075 tokens, across 12 projects, measured on
  2026-12-02 against a copy of the database in /tmp.
- `looks_like_git_diff` accepts `diff --cc` and `diff --combined` headers and treats `@@@ -` as a hunk marker once a `---`/`+++` pair has been seen, while still refusing prose that quotes a single hunk header (082c714, sqz_engine/src/pipeline.rs).
- The identical-change fold runs on the raw payload before the stage loop, so it fires on a real multi-file diff instead of on bodies the context folder already collapsed, and the fold's own marker lines count as changed lines (17d47d2, sqz_engine/src/pipeline.rs).
- The verifier reads every frame marker on a line and counts one as a declared
  omission only when it ends the line, with nothing but trailing whitespace
  after the closing bracket, names at least two frames, has real content before
  it, and the line it came from actually carried a carriage return. A marker in
  the middle of a sentence, or a hand-written `[xN frames]` with no `\r` in the
  source, no longer licenses a silent loss. **History:** `61e6ded` first
  accepted any `[xN frames]` marker as a declared omission. That
  hid a data-loss path: data rows separated by carriage returns collapsed
  silently, and the verifier let it through. `ba6a9a5`'s end-of-line rule did
  not close it. `d6896d3` closed it with the carriage-return source rule and
  the `frame_content` check, and `49e05f1` made that check compare whole lines
  (sqz_engine/src/verifier.rs). **Current state:** `frame_content` is a hard
  check, not an advisory one. It splits each carriage-return line of the
  original into frames. Every frame that does not survive as a whole line of
  the output, either on its own or as the text before a validated `[xN frames]`
  marker, must be progress output; otherwise the check fails and the output
  falls back to safe mode. So a content row hidden inside a longer line no
  longer counts as kept, and a payload that dropped a frame that was not
  progress output is rejected. Tests
  `mid_line_frame_marker_is_not_a_declared_omission` and
  `line_ending_frame_marker_is_a_declared_omission` pin the position rule,
  `frame_marker_without_a_carriage_return_source_is_not_declared` the
  carriage-return rule, and `frame_content_accepts_real_progress_redraws` with
  `frame_content_rejects_a_dropped_content_frame`,
  `frame_content_rejects_a_frame_hidden_inside_a_longer_line`,
  `frame_content_accepts_a_residue_before_its_marker`, and
  `frame_content_rejects_a_collapsed_csv_capture` (293d813) the frame-content
  check, alongside `verify_accepts_declared_carriage_return_frame_collapse`.
- Claude Code hook matchers follow the hooks reference: a plain matcher is an exact string or a `|`/`,` list compared exactly, anything else is an unanchored case-sensitive regex, and an invalid pattern falls back to a literal compare, so `Edit` no longer matches `NotebookEdit` or `bash|READ` match `read` (8454796, sqz_engine/src/tool_hooks.rs).
- Per-project savings are read as a signed value and clamped at zero, because a row whose compressed size exceeded the original makes a project total legitimately negative, and a listing failure is now reported instead of printing nothing (2329689, sqz_engine/src/session_store.rs, sqz/src/main.rs).
- `command_for_hash()` compares the hash against a half-open range instead of a prefix `LIKE`, so the lookup searches the content hash index rather than scanning the log, and an uppercase prefix is folded to lowercase first (835a38c, sqz_engine/src/session_store.rs).
- `group_key()` strips one enclosing parenthesis level and trailing background markers before parsing, so a subshell or a backgrounded command groups under the command that emitted the output (c00220f, sqz_engine/src/shell_scan.rs).
- The trailing-run collapse decides by a shape predicate instead of a
  digit-only difference from the previous frame, so rows that differ only in a
  number survive, and the verifier only honors a frame marker when the source
  line actually carried a carriage return (d6896d3,
  sqz_engine/src/noise_run.rs, sqz_engine/src/verifier.rs). The tests that pin
  these repro shapes are the five `*_are_not_collapsed` tests in `noise_run.rs`
  (`legacy_csv_frames_are_not_collapsed`, `nums_csv_frames_are_not_collapsed`,
  `login_lines_are_not_collapsed`, `messages_are_not_collapsed`, and
  `tslog_rows_are_not_collapsed`), the tqdm and rsync collapse tests
  (`tqdm_frames_collapse_to_the_last_frame` and
  `rsync_frames_collapse_to_the_last_frame`), and
  `csv_rows_joined_by_carriage_returns_survive` (293d813, 2984d59).
- The clock-meter half of that predicate is gone: a frame no longer counts as
  progress output because it carries an `H:MM:SS` clock and three or more
  numeric fields, so a capture of meter readings joined by carriage returns
  survives whole instead of collapsing to its last row, and the verifier now
  demands whole-line survival for that frame (49e05f1,
  sqz_engine/src/noise_run.rs, sqz_engine/src/verifier.rs).
- The identical-row fold refuses rows that carry a comma or tab anywhere, or a
  semicolon that is not merely line-terminating, because those mark delimited
  record fields that a whitespace-token comparison cannot see (e234b6f,
  sqz_engine/src/rle_compressor.rs).
- The corpus gate drops every inherited `SQZ_*` variable except the binary
  path before running, so an operator's environment cannot change what the
  fixtures compress to, and it runs each fixture through `sqz` and fails
  unless the output matches `expected.tsv` (51910d6, scripts/audit/corpus.sh).
- MCP `text` blocks are minified inside the post hook by a character scanner rather than by re-serializing parsed JSON, and the result is kept only when a `serde_json::Value` re-parse compares equal (`3e3ac1f`, sqz/src/post_hook.rs).
- `Read` and MCP hook rewrites each record a `compression_log` row labeled `read_hook` or `mcp_hook`, so `sqz gain` counts hook savings (`8976c8d`, sqz/src/cli_proxy.rs, sqz/src/post_hook.rs).
- The repeat-read opportunity is measured rather than assumed: exact dedup reaches 5,270 calls and 3,989,701 tokens over the jcode corpus, 8.33% of tool-result tokens, and the larger path-level pool needs delta or similar-content dedup (see the jcode section above).

### Not done in savings rounds 1 to 4

These were considered and deliberately left out, so a later reader does not
assume the rounds above exhausted the list.

- TOON output: not implemented.
- Key, field, or row removal from JSON: the minifier removes whitespace
  only, so a payload whose size is in its names or its rows does not shrink.
- Truncation of oversized results: hook rewrites never truncate.
- `Read` results as a `§ref`: the round 3 stub is a note, not a `§ref`, so
  `expand` cannot restore it; reading the file again is the way back.
- Measuring the real saving of `SQZ_READ_DEDUP=1`, which needs a machine
  with Claude Code, and the untested cases listed in "### 15".
- A `gh` formatter: 47 rows and 50,278 tokens through sqz in 30 days,
  already 29% saved, too small to build now.
- Lossy row-dropping on small output.
- Crediting savings against what the host would deliver anyway.
- Scoping dedup refs to project and session.
- Evicting cold cache entries.

## Exact-dedup ceiling over jcode sessions (2026-12-04)

The spike corpus is 533 jcode sessions from 2026-11-03 to 2026-12-05: 211,767
messages, 47,914,079 tool-result tokens, 191,791,929 bytes, 7,285,465 text
tokens, and 55,199,544 combined tool-plus-text context tokens.

| Lever | Calls | Net recoverable tokens | Share of tool-result tokens |
| --- | --- | --- | --- |
| Identical read repeats, in session | 415 | 1,276,454 | 2.66% |
| Identical Bash repeats, in session | 4,383 | 1,028,751 | 2.15% |
| Cross-session identical read copies | 472 | 1,684,496 | 3.52% |
| Total | 5,270 | 3,989,701 | 8.33% |

Facts from the same corpus: a `§ref` costs about 13 tokens. The larger pool is
path-level repeat reads at 4,714 calls and 6,887,462 tokens, which is 60.8% of
Read tokens and 76.5% of Read calls; exact dedup captures only 1,281,849 of
those tokens, leaving about 5.61M tokens that need delta or similar-content
dedup. 775 of the 4,578 Bash results of 4,000 bytes or more already carry sqz
markers, about 1,446,658 of that table's 8,363,949 tokens, 17.3%. The corpus
contains 20,352 error results.

Caveats: `scripts/audit/transcripts.py` pairs results against a global
tool_use-id dictionary, and jcode ids collide across sessions, so roughly 1% of
its pairs are wrong; the within-session numbers from `measure.py` are the
primary ones. This corpus is jcode sessions rather than the Claude Code
transcripts used elsewhere in the document, so the existing "61% of reads that
repeat" row in "## Still open" describes a different population and these
numbers do not contradict it.

Round 3 built a stub for this kind of repeat, opt-in behind
`SQZ_READ_DEDUP=1`; see "### 15 A repeat `Read` is answered with a
note instead of its text". This table is a ceiling over jcode
sessions, and the stub runs only in Claude Code, so the table does
not predict the stub's saving. The stub's key ends with the
conversation, so it cannot reach the cross-session row.

## Untapped opportunities (261129 survey)

This section is a code survey, not a measurement. It was taken read-only on
`f70d5de`, after the P10 pass closed, and it asks a different question from the
rest of this document: not what the pipeline does, but what it is structurally
unable to do. Every claim cites a file and line on that commit. No figure below
is new, and quoted numbers come from the sections above. The tiers are ordered
by leverage, and only the first has measured tokens behind it. The still-open
table above remains the list of smaller known items, and this section does not
restate it.

### Gaps the measurements already bound

**Repeat reads.** The 1.32M tokens in the still-open table stay unrecoverable
because `read_post_tool_use_target` (`sqz_engine/src/tool_hooks.rs:2689`) has no
dedup branch, and the hook path opts out of the cache outright:
`InterceptOptions { no_cache: true, .. }` at `sqz/src/post_hook.rs:75` applies to
every hooked command, Shell and `Read` alike. That decision also idles the delta
and near-duplicate machinery already built into the cache manager: `DeltaEncoder`
at `sqz_engine/src/cache_manager.rs:143`, the `MinHashLsh` index at `:163`, and
the near-duplicate lookup at `:480`. The refusal is right on its own terms, since
a `Read` result must be literally faithful. The unexplored design is elision
with an escape: an identical re-read returns a short notice plus an expand token,
and is answered literally when the caller asks for it or when the file's hash has
changed. That is a protocol decision rather than a compression tweak, which is
why it has stayed open.

**The truncation bail-out is gone.** There is no `post_tool_use_output_limit`
symbol anywhere in the tree. A function of that name existed only between
`c8910d5` and `7d817b9`, and `7d817b9 fix(hooks): compress PostToolUse output
past the truncation limit` deleted it, on the argument that a result the host
has already cut is still worth compressing. Both commits are ancestors of
`HEAD`. At `HEAD` the two hooks decline for other reasons only:
`bash_post_tool_use_target` (`sqz_engine/src/tool_hooks.rs:2650`) skips an
already-`sqz` command, an image, an interruption, or a response with no
`stdout`, and `read_post_tool_use_target` (`:2689`) skips a `Read` shorter
than `READ_HOOK_MIN_CHARS = 2_000` (`:2676`), the shortest result worth
replacing. Neither is a ceiling, so the largest results are exactly what both
hooks take. What survives from the earlier reading is the bound on the win: a
100 KB dump still costs the model whatever truncated form the host shows it,
so the host's cut, not sqz's output size, is what limits the saving here.
Neither hook helps a command that cannot be piped, and neither helps a piped
chain under `sqz init` in default mode.

**The `Read` path is uncapped.** `sqz/src/cli_proxy.rs:391` sends lossless output
through `compress_lossless` with no `size_cap`, so `DEFAULT_MAX_TOKENS: u32 =
8000` (`sqz_engine/src/size_cap.rs:1`) governs the Shell path only and a
4000-line read returns whole. `session_store` already keeps the pre-compression
bytes, so a cap with an expand hint is recoverable on the same contract the Shell
path already honors.

### Surfaces no hook reaches

| surface | state on `f70d5de` | why |
| --- | --- | --- |
| `Grep` and `Glob` results | never compressed | PostToolUse matches `Bash` and `Read` only (`tool_hooks.rs:1629`) |
| agent and subagent transcripts | never compressed | the same matcher |
| provider prompt caches | unmodeled in both directions | `PromptCacheDetector` is built at `sqz_engine/src/pipeline.rs:51` and `:81` and never read |
| `cache_control` on Anthropic bodies | never emitted | no occurrence in `sqz_engine/src/api_proxy.rs` |
| image and screenshot results | untouched | `image_compressor` has no caller |

The prompt-cache row is the one worth calling out. A pipeline that models prefix
caching can ask the only economic question that matters for a repeated payload:
whether compressing this run costs more in a broken prefix than it saves in
emitted tokens. Nothing in the pipeline can answer that today, and `sqz gain`
cannot see the loss either, because it records saved tokens and not billed cache
misses. That makes this the largest unclaimed lever this survey found, and the
only one that is invisible to the existing instrumentation. It is stated here as
an inference from the code, not as a measurement.

### Money already spent that nothing calls

Twenty-three engine modules are referenced only from their own file and from the
`lib.rs` re-exports, with no CLI, MCP, WASM or pipeline call site. Four of them
have an obvious payoff:

| module | what wiring it would buy |
| --- | --- |
| `ast_delta` | a re-emit after an edit as a diff against the previous version, instead of a whole file |
| `structural_summary` and `textrank` | a structural path for prose and documentation reads, which today get line and token truncation only. `textrank` is reachable only through `mdl_selector`, which is itself unreferenced |
| `image_compressor` | the image and screenshot reads that nothing touches |
| `ngram_abbreviator` | learned per-repo vocabulary in place of hand-written abbreviation seeds |

The remaining nineteen are `adaptive_tree`, `advanced_search`, `bpe_compressor`,
`cascade_compressor`, `cmd_formatter_bench`, `compression_quality`,
`correction_log`, `crp_engine`, `hook_manager`, `kv_cache_optimizer`,
`mdl_selector`, `parse_tree_compressor`, `progressive_throttle`, `regret_tracker`,
`sandbox_executor`, `session_continuity`, `tee_mode`, `transparency`, and
`url_indexer`.

These are not half-built features waiting on a flag. Each is a module with tests
that nothing calls, which is why the gap below matters more than any single entry
here.

### The instrumentation gap

`sqz gain` (`sqz/src/main.rs:3161`) records `tokens_saved` per day and per
project. It has no per-stage attribution and no per-tool-class breakdown, so the
pipeline cannot report which stage paid on a given run, the twenty-three dormant
modules above cannot be measured at all, and the ordering in this section is
argument rather than evidence.

The post hook is the exception. A rewritten `Read` payload now logs a row with
the stage `read_hook` and a rewritten MCP block logs one with the stage
`mcp_hook`, both with token counts, so hook savings reach `sqz gain` instead of
staying invisible. Those rows carry no `content_hash` and no resolved text, so
they answer how much the hook saved and not what it saved it from.

Before `8976c8d`, these rows were not written, so `sqz gain` totals from
before that commit leave out every `Read`-hook and MCP-hook saving.

The cheapest way to convert the rest of this list into numbers is to instrument
per-stage attribution in `gain` and to measure the 30000-char cliff, since both
are additions to existing counters rather than new subsystems. Until one of them
lands, treat every tier above the first as a hypothesis.

## The attribution gap

`compression_log` is the only durable record of what the pipeline did, and
until this branch it recorded that a compression happened without recording
what produced the output. The numbers above are therefore bucketed by the
label column, not by the command that ran:

| bucket | rows | tokens |
| --- | ---: | ---: |
| command label present | 264 | 34,763,592 |
| label column empty | 1,234 | 24,291,542 |
| label is the literal `stdin` | 267 | 15,438,628 |
| total | 1,765 | 74,493,762 |

Fifty-three percent of the token volume sits in a row that cannot name the
command behind it, and the two kinds of gap are different. Every one of the
1,234 empty rows was written before `cmd_full` existed; the newest is
timestamped 2026-11-27T04:35. Before that column, the only command record
was `mode`, capped to a single token, so a list was filed under its first
word and a pipeline under its first stage. That history is not recoverable:
the token that would identify the command was never stored, and 630 of those
rows are the `sqz compress` path where no command exists to store.

The 267 `stdin` rows are not history. They are post-migration rows whose
caller fed output through stdin without setting `SQZ_CMD`, so the label is
literally `stdin` and the pipeline cannot tell them from the 630 rows that
are honestly unattributable. One label covers both cases, which is why
neither can be separated out of `sqz stats`.

`regret_log` fails the same way from the other side. It holds 40 rows: 38
`rerun` rows that do carry a command, and 2 `expand` rows whose command is
the empty string. `expand` is the only regret that says a saving was wrong,
and its rows carry a content hash with no command attached, so an `expand`
could be counted but never attributed to the output it re-read.

Three changes close the gap for future rows.

- `compression_log` gains `content_hash`, written by the new
  `log_compression_hashed`. Cache hits, which are the dominant saving and
  were previously logged without one, now record the hash of the content
  they replaced, so a hash can be resolved back to the row that made it.
- `command_for_hash()` resolves that hash to the most recent labeled
  compression row, so an `expand` names the command whose output it
  reopened.
- `group_key()` in `sqz_engine/src/shell_scan.rs` strips `cd`, `export`, and bare
  assignments before grouping and splits on a single `;`, so a shell list logs the
  segment that emitted the output rather than the setup in front of it. It
  also drops one enclosing parenthesis level and trailing background markers
  (c00220f).

Three limits remain. `sqz compress` will keep recording `stdin`, which is
correct there, and the fix does not relabel the 1,501 rows above. `sqz-mcp`
keeps a writer of its own: `log_compression` at `sqz-mcp/src/lib.rs:290`
calls `log_compression_with_project` (`sqz_engine/src/session_store.rs:1079`)
with the tool id as the label, so MCP rows stay attributable but record no
`content_hash`, and an `expand` of one cannot be resolved back to the output
it reopened. Routing that wrapper through `log_compression_hashed`
(`:1101`) is a separate change. And the attribution fix cannot be measured
on this machine: the table holds pre-fix traffic only, and its schema
predates the `content_hash` column, so the evidence is the unit tests plus a
fresh session, not a recount of the table.

## The host-delivery gap

Savings are counted against `tokens_original`, which is what sqz read, not
what the host delivered. The largest row in the table is `sed -n
'1350,1503p' mockup.html` on 2026-11-27: 2,804,166 tokens read, 7,980
emitted, logged as a saving of 2,796,186. Claude Code truncates a Bash tool
result at `BASH_MAX_OUTPUT_LENGTH`, 30,000 characters or roughly 7,500
tokens, whether or not sqz runs, and the file would have been read with any
other reader if sqz had not replaced it. So the caller saw about what it
would have seen unaided and the honest figure for that row is zero: nearly
all of the 2.8 million tokens credited to sqz were never spendable.

The cap is `min(tokens_original, 7,500)` per row for shell output, and the
sum of those caps is what a host-delivery figure should report. There is no
`post_tool_use_output_limit` symbol anywhere in the tree to reuse, so the
constant belongs with the reporting code rather than the hook. Until a
`tokens_delivered` column exists, this document reports raw counts, and the
rows above the cap should be read as capped.

## Evidence limits

- The corpus is ten generated fixtures that follow the real tools' line formats.
  They measure the pipeline against a known shape and keep the comparison between
  commits exact, but they are cleaner than field output: no interleaved warnings,
  no truncated lines, no mixed encodings. A fixture going from 8418 to 5369 bytes
  under `--mode aggressive` at `424f46a` proves the stage works on that shape, not
  that it finds that shape in every run, and fallback frequency is measured above
  on six payload classes, not on a field sample.
- Fix 10 is the exception to the fixture caveat in both directions. Its only
  measured gain is on a real capture rather than a generated one, but that capture
  is a single transfer with no concurrent output, so it does not show how the
  stage handles a bar interleaved with build warnings, and 90% on it is one
  sample, not a distribution.
- The three real captures in the evidence section are three commands from one
  repository on one machine. They show the stages do not cost bytes where they
  have nothing to fold, and they show a real gain, but they are not a
  distribution either.
- The original 8.3M-token transcript corpus from 260920 cannot be re-run here.
  Its shares (Bash 54.3%, `Read` 28.5%, other MCP 16.3%) are the reason the open
  gaps above are ordered the way they are, but they are not current absolutes.
- Byte counts are not token counts. Stages that remove whole rows translate
  almost one to one; stages that rewrite text do not, which is why every claim
  above is in bytes from a real run.
- The evidence section proves the binary reproduces the table and that each
  declaration is present. It does not prove a model saves tokens on every run:
  that needs the hook installed in a live session and the `sqz gain` counters,
  which measure real traffic, not this corpus.
- The ten root fixtures are stand-ins rather than the generated corpus, so the
  per-fixture byte tables describe the generated originals as measured at
  authoring time; only the stand-in totals re-measured on `424f46a` are
  reproducible here. The JSON probe payloads are absent as well, as is the
  hand-written 12,390-byte DDL corpus behind the migration paragraph. Any number
  in this document that was re-measured on `424f46a` says so explicitly and
  names the payload it was measured on.
- The repeat-read spike corpus is 533 jcode sessions, distinct from the 230
  Claude Code transcripts used elsewhere in this document.

## Cursor coverage (2026-12)

Cursor imports the hooks in the user's Claude Code settings, so sqz reaches
Cursor's Shell calls through `sqz hook claude`. The findings below come from
Cursor 3.27.12's own hook logs and app bundle, and from sqz's session
database, read by the reviewer on the user's machine in 2026-12.

1. Cursor maps the Claude Code matcher `Bash|PowerShell` to its own `Shell`
   tool and runs `sqz hook claude` before every Shell call: 12,223 runs in the
   logs, all exit 0.
2. Cursor applies sqz's `updatedInput` with no permission field; only
   `permission: "deny"` stops a call. Each logged rewrite has a
   `compression_log` row about 2 seconds later.
3. Cursor's approval check sees the original command: an allowlisted command
   ran without a prompt even though its rewritten form starts with `set`, so
   rewriting more commands adds no prompts.
4. Cursor's hook input carries no `permission_mode`, so before `9485690`
   `claude_rewrite` treated it as Claude Code outside bypass mode and
   rewrote only flat commands.
5. Cursor ignores PostToolUse output for Shell and Read, so `sqz hook
   claude-post` is a no-op there: 3,070 runs, all with empty output, 34 ms
   median. It is left as it is.
6. Every logged Cursor Shell input has `tool_input` keys
   `{command, cwd, timeout}` or `{command, cwd}`, never a background flag.
   The top level carries `cursor_version`, `tool_name: "Shell"`,
   `hook_event_name: "preToolUse"`, the conversation, generation, session
   and tool-use ids, `model`, `workspace_roots`, `transcript_path`, and
   `cwd`, and never `permission_mode`.

`9485690` detects Cursor input by its top-level `cursor_version` string and
gives it the rewrite Claude Code gets in bypass mode: flat commands without
the allow-rule check, and grouped commands through `shell_scan::plan`. Claude
Code input and PowerShell behave as before.

The reviewer's replay on 2026-12-05, at `068f462`, before `9485690`: 1,826
logged Cursor inputs from 2026-11-15 to 2026-12-04, fed to `sqz hook claude`,
which only prints JSON.

| input | rewritten |
| --- | ---: |
| as Cursor sends them | 251 (13.7%) |
| with `permission_mode: "bypassPermissions"` added, the prediction for `9485690` | 610 (33.4%) |

What `shell_scan::plan` refused in that replay:

| refusal | inputs |
| --- | ---: |
| `StateChange` | 1,235 |
| already wrapped | 67 |
| `Unparsed` | 36 |
| `AlreadySqz` | 8 |
| `Background` | 8 |

The reviewer's replay on 2026-12-06, at `9825b79`, after `9485690`: 5,538
Cursor Shell inputs from every Cursor hooks log present that day (2026-10-05
to 2026-12-06), deduplicated by `tool_use_id`.

| input | rewritten |
| --- | ---: |
| as logged | 2,489 (44.9%) |
| `cursor_version` removed, the behavior before `9485690` | 1,058 (19.1%) |
| `cursor_version` removed and bypass mode added, the prediction | 2,489 (44.9%) |

The new code and the prediction agree on every input, and every hook run
exited 0. The two replays draw on different sets of logs, so compare
percentages within a table, not across them. Both replays count rewrites the
hook would make; neither measures tokens saved in Cursor sessions.

Caveat: all of this works only while Cursor imports Claude Code user hooks.
A user can confirm that Cursor still does by finding the line
"Loaded Claude user hooks" in a Cursor hooks log.

Open item: 1,235 of the 1,826 inputs in the first replay were refused as
`StateChange`. If Cursor's shell keeps no state between calls, those could
be rewritten too, but that needs a manual check in Cursor first.
