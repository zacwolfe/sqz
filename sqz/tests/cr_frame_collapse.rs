/// End-to-end tests for carriage-return frame collapse on meter captures.
///
/// A meter capture is clock-shaped status rows redrawn onto one line with
/// carriage returns. Those rows are data, not progress display, so the
/// collapse must never fold them away; the only legitimate loss is a trailing
/// run of redraws announced by a `[xN frames]` marker.
use std::process::{Command, Output};
use std::path::PathBuf;

// ── helpers ───────────────────────────────────────────────────────────────────

fn sqz_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_sqz"))
}

fn sandboxed<'a>(cmd: &'a mut Command, home: &std::path::Path) -> &'a mut Command {
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("APPDATA", home.join("AppData"))
        .env("SQZ_DB_PATH", home.join("sessions.db"))
        .env("SQZ_NO_DEDUP", "1")
        // Mirror the fixture harness: never inherit session or formatting env
        // from the caller, so stdout stays the pure compressed text.
        .env_remove("JCODE_SESSION_ID")
        .env_remove("SQZ_QUIET")
        .env_remove("SQZ_NO_ABBREV")
        .env_remove("SQZ_JSON_SUMMARIZE_DEEP")
        .env_remove("SQZ_JSON_MAX_DEPTH")
        // Keep the abbreviation stage out of the way: these tests assert the
        // frame-collapse output exactly, and repeated phrases like
        // "of 1530 MB" would otherwise be replaced with «A1» tokens.
        .env("SQZ_NO_ABBREV", "1")
}

fn run_with_stdin(args: &[&str], stdin: &str) -> Output {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let mut child = sandboxed(Command::new(sqz_bin()).args(args), home.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to spawn sqz");
    child.stdin.as_mut().unwrap().write_all(stdin.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

// ── fixtures ──────────────────────────────────────────────────────────────────

/// Twelve CR-joined meter-reading frames, newline-terminated, above the
/// pipeline's 200-byte noise gate.
fn meter_capture() -> String {
    let rows = [
        "00:01:17 400 7 3 90",
        "00:02:34 410 8 4 91",
        "00:03:51 420 9 5 92",
        "00:05:08 430 10 6 93",
        "00:06:25 440 11 7 94",
        "00:07:42 450 12 8 95",
        "00:08:59 460 13 9 96",
        "00:10:16 470 14 10 97",
        "00:11:33 480 15 11 98",
        "00:12:50 490 16 12 99",
        "00:14:07 500 17 13 90",
        "00:15:24 510 18 14 91",
    ];
    let mut text = rows.join("\r");
    text.push('\n');
    text
}

// ── tests ─────────────────────────────────────────────────────────────────────

/// A capture of clock-shaped meter rows must come out byte-identical: the
/// rows are data, so no frame collapse may fire on them and no frame marker
/// may appear.
#[test]
fn meter_capture_passes_through_untouched() {
    let input = meter_capture();
    let o = run_with_stdin(&["compress", "--no-cache"], &input);
    assert!(
        o.status.success(),
        "sqz compress failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(out.as_ref(), input.as_str(), "meter capture must pass through byte-identical");
    assert!(!out.contains("[x"), "no frame marker may appear: {out:?}");
}

/// Percentage frames interrupted by one meter row: the meter row must survive
/// as a whole line, and only the trailing percentage run behind it may
/// collapse, announced by its `[x6 frames]` marker.
#[test]
fn meter_row_survives_among_percentage_frames() {
    let rows = [
        "fetch 10% of 1530 MB",
        "fetch 20% of 1530 MB",
        "fetch 30% of 1530 MB",
        "00:05:30 400 7 3 90",
        "fetch 50% of 1530 MB",
        "fetch 60% of 1530 MB",
        "fetch 70% of 1530 MB",
        "fetch 80% of 1530 MB",
        "fetch 90% of 1530 MB",
        "fetch 100% of 1530 MB",
    ];
    let mut input = rows.join("\r");
    input.push('\n');
    let o = run_with_stdin(&["compress", "--no-cache"], &input);
    assert!(
        o.status.success(),
        "sqz compress failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(
        out.as_ref(),
        "fetch 10% of 1530 MB\n\
         fetch 20% of 1530 MB\n\
         fetch 30% of 1530 MB\n\
         00:05:30 400 7 3 90\n\
         fetch 100% of 1530 MB [x6 frames]\n"
    );
    assert!(
        out.contains("00:05:30 400 7 3 90"),
        "the meter row must survive: {out:?}"
    );
    assert!(!out.contains('\r'), "no carriage return may survive: {out:?}");
}

/// A 60-record CSV capture, header plus 59 comma rows behind carriage
/// returns, must pass through byte-identical: every row is data, so no frame
/// collapse may fire and no frame marker may appear.
#[test]
fn csv_rows_joined_by_carriage_returns_survive() {
    let greek = [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta", "iota",
        "kappa", "lambda", "mu", "nu", "xi", "omicron", "pi", "rho", "sigma", "tau",
        "upsilon", "phi", "chi", "psi", "omega",
    ];
    let mut input = String::from("id,name,amount");
    for i in 1..=59 {
        let name = if i == 1 {
            "alpha"
        } else if i == 59 {
            "omega"
        } else {
            greek[(i - 1) % greek.len()]
        };
        let amount = 10.0 + (i as f64 - 1.0) * 89.0 / 58.0;
        input.push_str(&format!("\r{i},{name},{amount:.2}"));
    }
    input.push('\n');
    let o = run_with_stdin(&["compress", "--no-cache"], &input);
    assert!(
        o.status.success(),
        "sqz compress failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let out = String::from_utf8_lossy(&o.stdout);
    assert_eq!(
        out.as_ref(),
        input.as_str(),
        "csv capture must pass through byte-identical"
    );
    assert!(!out.contains("[x"), "no frame marker may appear: {out:?}");
}
