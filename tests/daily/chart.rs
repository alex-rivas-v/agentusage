use chrono::{NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{FIXTURE, Fixture, opencode::database};

const BASE: &[&str] = &["chart", "--to", "2025-01-03", "--timezone", "utc"];

fn chart(f: &Fixture, args: &[&str], width: u16, height: u16) -> String {
    let output = f
        .command()
        .env("COLUMNS", width.to_string())
        .env("LINES", height.to_string())
        .args(BASE)
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains('\x1b'));
    assert!(!text.contains("SYNTHETIC_PRIVATE_SENTINEL"));
    text
}

#[test]
fn every_range_preserves_daily_rows_at_any_width() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let to = NaiveDate::from_ymd_opt(2025, 1, 3).unwrap();
    for days in [7, 30, 60, 90] {
        let range = days.to_string();
        let args = ["--json", "--agent", "codex", "--days", &range];
        let narrow = chart(&f, &args, 16, 10);
        assert_eq!(narrow, chart(&f, &args, 600, 40));
        let report: Value = serde_json::from_str(&narrow).unwrap();
        for cols in [25, 600] {
            let text = chart(&f, &["--agent", "codex", "--days", &range], cols, 16);
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(text.contains(concat!("AgentUsage v", env!("CARGO_PKG_VERSION"))));
            assert!(
                flat.contains(&format!("/ last {days} days"))
                    || flat.contains(&format!("/ {days} days")),
                "{text}"
            );
            assert!(flat.contains("120"), "{text}");
            assert!(text.contains("Subscription quota"));
            assert!(text.contains("Breakdown"));
            assert!(
                text.lines()
                    .all(|line| line.chars().count() <= usize::from(cols)),
                "width {cols}: {text}"
            );
        }
        let rows = report["rows"].as_array().unwrap();
        assert_eq!(rows.len(), days);
        for (i, row) in rows.iter().enumerate() {
            let date = to - chrono::Days::new((days - 1 - i) as u64);
            assert_eq!(row["key"]["from"], date.to_string());
            assert_eq!(row["key"]["to"], row["key"]["from"]);
        }
        assert_eq!(report["command"], "chart");
        assert_eq!(report["coverage"], "partial");
        assert_eq!(rows[days - 3]["metrics"]["total"], 120);
        assert_eq!(rows[days - 2]["coverage"], "unavailable");
        assert!(rows[days - 2]["metrics"]["total"].is_null());
        assert_eq!(rows[days - 1]["metrics"]["total"], 0);
        assert_eq!(
            report["summary"],
            json!({
                "total":120,"daily_average":{"numerator":120,"denominator":2},
                "peak_day":{"day":"2025-01-01","value":120},"days_with_values":2
            })
        );
    }
    let report: Value =
        serde_json::from_str(&chart(&f, &["--json", "--agent", "codex"], 80, 24)).unwrap();
    assert_eq!(report["rows"].as_array().unwrap().len(), 7);
}

#[test]
fn empty_history_marks_today_and_uses_null_summary() {
    let f = Fixture::new();
    let before = Utc::now().date_naive();
    let output = f.run(&["chart", "--json", "--timezone", "utc", "--agent", "codex"]);
    let after = Utc::now().date_naive();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    assert!(report["to"] == before.to_string() || report["to"] == after.to_string());
    assert_eq!(report["coverage"], "unavailable");
    assert!(
        rows[..6]
            .iter()
            .all(|row| row["key"]["in_progress"] == false)
    );
    assert_eq!(rows[6]["key"]["in_progress"], true);
    assert_eq!(rows[6]["agents"], json!([]));
    assert_eq!(
        report["summary"],
        json!({"total":null,"daily_average":null,"peak_day":null,"days_with_values":0})
    );
    let text = chart(&f, &["--agent", "codex"], 80, 24);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("n/a tokens"));
    assert!(flat.contains("Coverage unavailable"));
    assert!(flat.contains("30 of 30 days unavailable"));
    assert!(!text.contains('█'));
    let today = f.run(&["chart", "--agent", "codex"]);
    let today = String::from_utf8(today.stdout).unwrap();
    assert!(today.contains("Today so far"));
    assert!(today.contains("last 7 days"));
}

#[test]
fn wide_plots_show_days_narrow_plots_bucket_and_statistics_stay() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=14")
        .unwrap();
    let wide = chart(&f, &["--ascii"], 80, 24);
    let narrow = chart(&f, &["--no-color"], 25, 16);
    let tiny = chart(&f, &[], 5, 8);
    let unwrapped = |s: &str| s.split_whitespace().collect::<String>();
    for original in [&wide, &narrow, &tiny] {
        let text = unwrapped(original);
        assert!(text.contains(concat!("AgentUsagev", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains("tokens"));
        assert!(text.contains("Breakdown") && text.contains("days"));
        assert!(text.contains("Subscriptionquota"));
    }
    assert!(wide.contains("28 Dec 2024-03 Jan 2025"));
    assert!(wide.contains("# Codex") && wide.contains("+ OpenCode"));
    assert!(narrow.lines().all(|line| line.chars().count() <= 25));
    assert!(narrow.contains("28 Dec 2024"));
    // Diagnostics only appear on request.
    assert!(!wide.contains("Unattributed usage"));
    let verbose = chart(&f, &["--verbose"], 80, 24);
    let flat = verbose.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Unattributed usage"));
    assert!(flat.contains("4 tokens"));
}

#[test]
fn metrics_filters_and_unknown_components_leave_residuals_separate() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=11")
        .unwrap();
    for (metric, value) in [
        ("total", 23),
        ("input", 18),
        ("output", 5),
        ("cached", 7),
        ("reasoning", 2),
    ] {
        let text = chart(
            &f,
            &[
                "--json", "--agent", "opencode", "--model", "example", "--metric", metric,
            ],
            80,
            24,
        );
        let report: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["metric"], metric);
        assert_eq!(report["summary"]["total"], value);
        assert_eq!(report["rows"][4]["agents"][0]["agent"], "opencode");
        assert_eq!(report["unattributed"][0]["metrics"]["total"], 1);
    }
    db.execute_batch("UPDATE session_message SET data=json_remove(data,'$.tokens.cache.read')")
        .unwrap();
    let text = chart(&f, &["--json", "--metric", "cached"], 80, 24);
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["summary"]["total"], 60);
    assert_eq!(report["rows"][4]["coverage"], "partial");
    assert!(report["rows"][4]["metrics"]["cached_input"].is_null());
    assert!(report["rows"][4]["agents"][1]["metrics"]["cached_input"].is_null());
    let text = chart(
        &f,
        &["--json", "--agent", "opencode", "--metric", "cached"],
        80,
        24,
    );
    let report: Value = serde_json::from_str(&text).unwrap();
    assert!(report["summary"]["total"].is_null());
    assert_eq!(report["rows"][4]["coverage"], "unavailable");
}

#[test]
fn daily_integer_precision_and_window_sum_above_u64() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace(
                "\"input_tokens\":100",
                "\"input_tokens\":18446744073709551590",
            )
            .replace(
                "\"total_tokens\":120",
                "\"total_tokens\":18446744073709551610",
            ),
    );
    let db = database(&f);
    db.execute_batch(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',1735776000000)",
    )
    .unwrap();
    #[derive(Deserialize)]
    struct Summary {
        total: u128,
        peak_day: Peak,
    }
    #[derive(Deserialize)]
    struct Peak {
        value: u128,
    }
    #[derive(Deserialize)]
    struct Envelope {
        summary: Summary,
        rows: Vec<Value>,
    }
    let text = chart(&f, &["--json"], 80, 24);
    let report: Envelope = serde_json::from_str(&text).unwrap();
    assert_eq!(report.summary.total, 18_446_744_073_709_551_633);
    assert_eq!(report.summary.peak_day.value, 18_446_744_073_709_551_610);
    assert_eq!(
        report.rows[4]["metrics"]["total"].as_u64(),
        Some(18_446_744_073_709_551_610)
    );
    let text = chart(&f, &[], 41, 24);
    assert!(text.contains("tokens"));
    assert!(text.contains("Breakdown"));
    assert!(
        text.lines().all(|line| line.chars().count() <= 41),
        "{text}"
    );
}

#[test]
fn chart_uses_local_dates_and_rejects_invalid_flags() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let out = f
        .command()
        .env("TZ", "Etc/GMT-2")
        .args(["chart", "--to", "2025-01-03", "--json", "--agent", "codex"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["summary"]["peak_day"]["day"], "2025-01-02");
    for flags in [
        &["--days", "8"][..],
        &["--metric", "bad"],
        &["--from", "2025-01-01"],
        &["--json", "--ascii"],
        &["--json", "--no-color"],
        &["--json", "-v"],
    ] {
        let output = f.run(&[&["chart"][..], flags].concat());
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn pseudo_terminal_uses_dimensions_unicode_color_and_fallbacks() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _writer = database(&f);
    for (flags, no_color_env, term, ascii, color) in [
        (&[][..], false, "xterm", false, true),
        (&["--no-color"][..], false, "xterm", false, false),
        (&[][..], true, "xterm", false, false),
        (&["--ascii", "--no-color"][..], false, "xterm", true, false),
        (&[][..], false, "dumb", true, false),
    ] {
        let mut command = f.command();
        command
            .args(BASE)
            .args(flags)
            .env("TERM", term)
            .env("COLUMNS", "80")
            .env("LINES", "24")
            .env_remove("NO_COLOR");
        if no_color_env {
            command.env("NO_COLOR", "1");
        }
        let out = pty(command, 80);
        let plain = super::overview::strip_ansi(&out);
        assert_eq!(out.contains('\x1b'), color);
        assert_eq!(plain.contains("▂▅▇"), !ascii);
        assert_eq!(plain.contains("-=#"), ascii);
        assert!(plain.contains(concat!("AgentUsage v", env!("CARGO_PKG_VERSION"))));
        assert!(plain.contains("last 7 days"));
        assert!(plain.contains("Breakdown") && plain.contains("Subscription quota"));
        if color {
            // Stacked chart bars, legends, breakdowns and shares share Vista colors.
            assert!(out.contains("\x1b[38;2;93;231;202m"));
            assert!(out.contains("\x1b[38;2;186;166;255m"));
        }
        assert!(plain.lines().all(|line| line.chars().count() <= 80));
    }
}

pub(super) fn pty(mut command: std::process::Command, cols: u16) -> String {
    use std::{fs::File, io::Read, os::fd::FromRawFd, process::Stdio, ptr};
    let mut master = -1;
    let mut slave = -1;
    let size = libc::winsize {
        ws_row: 16,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: The pointers are valid and we take ownership of both returned descriptors.
    let (mut master, slave) = unsafe {
        assert_eq!(
            libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), &size),
            0
        );
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    };
    let mut child = command
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(command);
    let mut output = Vec::new();
    // On Linux the master returns EIO once the last slave descriptor closes.
    if let Err(error) = master.read_to_end(&mut output) {
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
    }
    assert_eq!(child.wait().unwrap().code(), Some(1));
    String::from_utf8(output).unwrap()
}

#[test]
fn all_chart_lines_fit_even_with_diagnostics() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _writer = database(&f);
    for cols in 1..=200 {
        let text = chart(&f, &["--verbose"], cols, 24);
        assert!(
            text.lines().all(|l| l.chars().count() <= cols as usize),
            "width {cols}: {text}"
        );
    }
}
