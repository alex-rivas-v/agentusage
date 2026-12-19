use serde::Deserialize;
use serde_json::{Value, json};

use super::{FIXTURE, Fixture, opencode::database};

const BASE: &[&str] = &["overview", "--to", "2025-01-03", "--timezone", "utc"];

#[test]
fn local_dashboard_without_subcommand_and_help_still_works() {
    let f = Fixture::new();
    let output = f.run(&[]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(concat!("AgentUsage v", env!("CARGO_PKG_VERSION"))));
    assert!(text.to_ascii_lowercase().contains("today"));
    assert!(text.contains("? Coverage unavailable"));
    assert!(text.contains("30 of 30 days unavailable"));
    assert!(text.contains("n/a tokens"));
    assert!(!text.contains("0%"));
    assert!(!text.contains('\x1b'));
    for args in [&["--help"][..], &["overview", "--help"], &["--version"]] {
        assert!(f.run(args).status.success());
    }
}

#[test]
fn windows_weights_gaps_and_residuals_follow_the_same_scan() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch(
        "UPDATE session_v2 SET tokens_input=24, tokens_output=6, tokens_reasoning=4,
             tokens_cache_read=14, tokens_cache_write=2;
         INSERT INTO session_message
             SELECT 'earlier', session_id, type,
                json_set(data, '$.time.completed', 1733788800000, '$.native.responseId', 'earlier')
             FROM session_message WHERE type='assistant';",
    )
    .unwrap();
    let output = f.run(&[BASE, &["--json"]].concat());
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "overview");
    assert_eq!(value["from"], "2024-12-05");
    assert_eq!(value["rows"].as_array().unwrap().len(), 30);
    assert_eq!(value["today"], json!({"total": 0, "coverage": "partial"}));
    assert_eq!(
        value["last_7_days"],
        json!({"total": 143, "coverage": "partial"})
    );
    assert_eq!(
        value["last_30_days"],
        json!({"total": 166, "coverage": "partial"})
    );
    assert_eq!(
        value["cache_hit_ratio"],
        json!({"numerator": 67, "denominator": 118})
    );
    assert_eq!(value["token_breakdown"]["output"], 25);
    assert_eq!(value["token_breakdown"]["reasoning"], 7);
    assert_eq!(value["agents"][0]["total"], 120);
    assert_eq!(value["agents"][0]["token_breakdown"]["input"], 100);
    assert_eq!(value["agents"][0]["token_breakdown"]["output"], 20);
    assert_eq!(
        value["agents"][0]["cache_hit_ratio"],
        json!({"numerator": 60, "denominator": 100})
    );
    assert_eq!(value["agents"][1]["total"], 23);
    assert_eq!(value["agents"][1]["token_breakdown"]["reasoning"], 2);
    assert_eq!(
        value["agents"][1]["cache_hit_ratio"],
        json!({"numerator": 7, "denominator": 18})
    );
    assert_eq!(value["unattributed"][0]["metrics"]["total"], 4);
    assert_eq!(value["sources"][1]["reasons"], json!(["session_residual"]));
    assert!(value["rows"][28]["metrics"]["total"].is_null());
    let flags = ["--json", "--agent", "opencode", "--model", "absent"];
    let output = f.run(&[BASE, &flags].concat());
    let filtered: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(filtered["coverage"], "unavailable");
    assert_eq!(filtered["agents"].as_array().unwrap().len(), 1);
    assert!(filtered["last_7_days"]["total"].is_null());
    assert!(filtered["cache_hit_ratio"].is_null());
    assert!(filtered["token_breakdown"]["input"].is_null());
    assert_eq!(
        filtered["unattributed"][0]["metrics"],
        value["unattributed"][0]["metrics"]
    );
    for flags in [
        &["--to", "0001-01-29"][..],
        &["--json", "--ascii"],
        &["--json", "--no-color"],
        &["--json", "--verbose"],
        &["--from", "2025-01-01"],
    ] {
        let output = f.run(&[&["overview"][..], flags].concat());
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn redirected_dashboard_adapts_and_keeps_warnings_visible() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=14")
        .unwrap();
    for width in [24, 32, 40, 48, 60, 75, 76, 79, 80, 100, 120, 160] {
        let output = f
            .command()
            .args(BASE)
            .env("COLUMNS", width.to_string())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.is_ascii() && !text.contains('\x1b'));
        assert!(text.lines().all(|line| line.len() <= width), "{text}");
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        for label in [
            "143 ~ tokens",
            "End day",
            "Last 30 days",
            "Breakdown",
            "Cache write",
            "# Codex",
            "+ OpenCode",
            "Partial coverage",
            "28 of 30 days",
            "?",
            "143~",
            "0~",
            "Cache hit 60.0% ~",
            "Cache hit 38.9% ~",
            "Input 100",
            "Cached 60",
            "Cache write 0",
            "Output 20",
            "Reasoning 5",
            "Subscription quota",
            "unavailable | local mode",
        ] {
            let haystack = if label.contains(' ') {
                &normalized
            } else {
                &text
            };
            assert!(haystack.contains(label), "{label:?} missing in {text}");
        }
        assert!(!text.contains("SYNTHETIC_PRIVATE_SENTINEL"));
        assert!(!text.contains("synthetic-response"));
        assert!(!text.contains("session_residual"));
        // Default dashboard hides technical reconciliation detail; JSON/--verbose retain it.
        assert!(!text.contains("4 unattributed"));
        assert!(!text.contains("across the scan"));
        assert!(!text.contains('*'));
        if width >= 60 {
            let verbose = f
                .command()
                .args(BASE)
                .args(["--verbose"])
                .env("COLUMNS", width.to_string())
                .output()
                .unwrap();
            let verbose_text = String::from_utf8(verbose.stdout).unwrap();
            assert!(verbose_text.contains("4 unattributed"));
            assert!(
                verbose_text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("across the scan (excluded from daily totals)")
            );
        }
        if width >= 60 {
            assert!(text.contains("28 Dec 2024-03 Jan 2025"), "{text}");
            let weekdays = text
                .lines()
                .find(|line| line.contains("Sat") && line.contains("Fri"))
                .unwrap();
            for day in ["Sun", "Mon", "Tue", "Wed", "Thu"] {
                assert!(weekdays.contains(day), "{weekdays:?}");
            }
            let values = text.lines().find(|line| line.contains("143~")).unwrap();
            assert!(values.contains('?') && values.contains("0~"), "{values:?}");
            if width <= 80 {
                assert!(text.contains(&format!("{}{}", "#".repeat(40), "+".repeat(8))));
            } else {
                assert!(text.contains('#') && text.contains('+'));
            }
        }
    }
}

#[test]
fn overview_keeps_large_counts_exact_and_optional_breakdowns_unknown() {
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
            )
            .replace("\"reasoning_output_tokens\":5,", ""),
    );
    let db = database(&f);
    db.execute_batch(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',1735776000000)",
    )
    .unwrap();
    #[derive(Deserialize)]
    struct Total {
        total: u128,
    }
    #[derive(Deserialize)]
    struct Envelope {
        last_7_days: Total,
        token_breakdown: Value,
    }
    let output = f.run(&[BASE, &["--json"]].concat());
    assert_eq!(output.status.code(), Some(1));
    let report: Envelope = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.last_7_days.total, 18_446_744_073_709_551_633);
    assert!(report.token_breakdown["reasoning"].is_null());
}

#[test]
fn terminal_dashboard_uses_unicode_and_agent_colors_with_no_color_fallback() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    for (flag, no_color_env, term, ascii, color) in [
        (None, false, "xterm", false, true),
        (None, true, "xterm", false, false),
        (Some("--no-color"), false, "xterm", false, false),
        (Some("--ascii"), false, "xterm", true, true),
        (None, false, "dumb", true, false),
    ] {
        let mut command = f.command();
        command
            .args(BASE)
            .args(flag)
            .env("TERM", term)
            .env("COLUMNS", "8")
            .env_remove("NO_COLOR");
        if no_color_env {
            command.env("NO_COLOR", "1");
        }
        let text = super::chart::pty(command, 80);
        assert_eq!(text.contains('\x1b'), color);
        assert_eq!(text.contains("▂▅▇"), !ascii);
        assert_eq!(text.contains("-=#"), ascii);
        assert_eq!(text.contains('█'), !ascii);
        assert_eq!(text.contains("■ OpenCode"), !ascii && !color);
        assert_eq!(text.contains("+ OpenCode"), ascii);
        assert!(!text.contains('▓'));
        assert!(text.contains(concat!("v", env!("CARGO_PKG_VERSION"))));
        if color {
            assert!(text.contains("\x1b[1;38;2;255;255;255mAgentUsage"));
            let block = if ascii { "+" } else { "█" };
            assert!(text.contains(&format!("\x1b[38;2;186;166;255m{}", block.repeat(8))));
            assert!(text.contains("\x1b[38;2;93;231;202m"));
        }
    }
}

#[test]
fn vista_aligns_the_seven_daily_bars_with_their_values_and_sidebar() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "UPDATE session_v2 SET tokens_input=tokens_input+4320000;
         WITH days(n, amount) AS (VALUES (0,720000),(1,330000),(2,210000),
             (3,1080000),(4,630000),(5,900000),(6,450000))
         INSERT INTO session_message
             SELECT 'day-'||n, id, 'assistant', json_object(
                'time',json_object('completed',1735862400000+n*86400000),
                'model',json_object('id','example','providerID','test'),
                'native',json_object('responseId','day-'||n),
                'tokens',json_object('input',amount,'output',0,'reasoning',0,
                     'cache',json_object('read',0,'write',0)))
             FROM session_v2, days;",
    )
    .unwrap();
    let mut command = f.command();
    command
        .args([
            "overview",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--to",
            "2025-01-09",
            "--no-color",
        ])
        .env("TERM", "xterm");
    let text = super::chart::pty(command, 80);
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines.len(), 21, "{text}");
    assert!(lines[2].starts_with("  4.32M tokens  /  last 7 days"));
    assert!(lines[2].ends_with("End day            450K"));
    assert!(lines[3].ends_with("4.32M ~"));
    assert!(lines[4].starts_with("  1.08M │                   ███"));
    assert!(lines[4].ends_with("Breakdown  /  7 days"));
    assert!(
        lines[5].ends_with("■ OpenCode        4.32M"),
        "{:?}",
        lines[5]
    );
    assert!(lines[6].ends_with("Input           4.32M"));
    assert!(lines[7].ends_with("├─ Cached           0"));
    assert!(lines[8].starts_with("   360K │ ███   ▇▇▇   ▁▁▁   ███   ███   ███   ███"));
    assert!(lines[8].ends_with("╰─ Cache write      0"));
    assert!(lines[9].ends_with("Output              0"));
    assert!(lines[10].ends_with("╰─ Reasoning        0"));
    assert!(lines[11].starts_with("          Fri   Sat   Sun   Mon   Tue   Wed   Thu"));
    assert!(lines[11].ends_with("Cache hit        0.0%"));
    assert_eq!(
        lines[12],
        "         720K  330K  210K  1.08M 630K  900K  450K"
    );
    assert_eq!(lines[14], format!("  {}", "■".repeat(48)));
    assert!(lines[15].ends_with("OpenCode  4.32M  100.0%"));
    assert_eq!(lines[17], "  Subscription quota");
    assert_eq!(lines[18], "  unavailable · local mode");
    assert!(lines[20].ends_with("22 of 30 days unavailable"));
}

#[test]
fn agent_breakdowns_omit_missing_metrics_and_render_zeroes() {
    let normalized = |output: std::process::Output| {
        let text = String::from_utf8(output.stdout).unwrap();
        (text.split_whitespace().collect::<Vec<_>>().join(" "), text)
    };
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE.replace("\"reasoning_output_tokens\":5,", ""),
    );
    let output = f.run(&[
        "overview",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
        "--agent",
        "codex",
        "--no-color",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let (flat, text) = normalized(output);
    assert!(flat.contains("# Codex 120 ~"), "{text}");
    for label in [
        "Input 100",
        "Cached 60",
        "Cache write 0",
        "Output 20",
        "Cache hit 60.0% ~",
    ] {
        assert!(flat.contains(label), "{label:?} missing in {text}");
    }
    assert!(!text.contains("Reasoning"), "{text}");
    assert!(!text.contains("n/a"), "{text}");

    let zero = FIXTURE
        .replace("\"input_tokens\":100", "\"input_tokens\":0")
        .replace("\"output_tokens\":20", "\"output_tokens\":0")
        .replace("\"cached_input_tokens\":60", "\"cached_input_tokens\":0")
        .replace(
            "\"reasoning_output_tokens\":5",
            "\"reasoning_output_tokens\":0",
        )
        .replace("\"total_tokens\":120", "\"total_tokens\":0");
    let z = Fixture::new();
    z.write("sessions", &zero);
    let output = z.run(&[
        "overview",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
        "--agent",
        "codex",
        "--no-color",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let (flat, text) = normalized(output);
    assert!(flat.contains("# Codex 0 ~"), "{text}");
    for label in [
        "Input 0",
        "Cached 0",
        "Cache write 0",
        "Output 0",
        "Reasoning 0",
    ] {
        assert!(flat.contains(label), "{label:?} missing in {text}");
    }
    assert!(!text.contains("Cache hit"), "{text}");
    assert!(!text.contains("n/a"), "{text}");
}

pub(super) fn strip_ansi(text: &str) -> String {
    let mut output = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        output.push(c);
    }
    output
}

#[test]
fn dashboard_header_uses_effective_timezone_offset_instead_of_local_label() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let output = f
        .command()
        .args([
            "overview",
            "--to",
            "2025-01-03",
            "--timezone",
            "local",
            "--no-color",
        ])
        .env("TZ", "Etc/GMT-2")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("UTC+02:00"), "{text}");
    assert!(!text.contains("LOCAL"), "{text}");

    let output = f
        .command()
        .args(BASE)
        .env("TZ", "Etc/GMT-2")
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("UTC"), "{text}");
    assert!(!text.contains("UTC+02:00"), "{text}");
}

#[test]
fn agent_breakdowns_keep_cache_hit_inside_and_separate_sections() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    let output = f
        .command()
        .args([
            "overview",
            "--to",
            "2025-01-03",
            "--timezone",
            "utc",
            "--no-color",
        ])
        .env("COLUMNS", "40")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<_> = text.lines().collect();
    let codex = lines
        .iter()
        .position(|line| line.starts_with("# Codex") && !line.contains('%'))
        .unwrap();
    let opencode = lines
        .iter()
        .position(|line| line.starts_with("+ OpenCode") && !line.contains('%'))
        .unwrap();
    let quota = lines
        .iter()
        .position(|line| line.trim() == "Subscription quota")
        .unwrap();
    let codex_hit = (codex + 1..opencode)
        .find(|&i| lines[i].starts_with("  Cache hit"))
        .unwrap();
    let opencode_hit = (opencode + 1..quota)
        .find(|&i| lines[i].starts_with("  Cache hit"))
        .unwrap();
    assert!(codex_hit > codex + 1 && lines[codex_hit - 1].contains("Reasoning"));
    assert!(opencode_hit > opencode + 1);
    assert!(!lines[codex_hit - 1].trim().is_empty());
    assert!(!lines[opencode_hit - 1].trim().is_empty());
    assert!(
        lines[codex_hit + 1..opencode]
            .iter()
            .any(|line| line.is_empty())
    );
    assert!(
        lines[codex..opencode]
            .iter()
            .any(|line| line.starts_with("  Input"))
    );
    assert!(
        lines[opencode..quota]
            .iter()
            .any(|line| line.starts_with("  Input"))
    );
}

#[test]
fn dashboard_respects_widths_ansi_and_unicode_at_wide_sizes() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch(
        "UPDATE session_v2 SET tokens_input=1000000, tokens_output=100000,
             tokens_reasoning=10000, tokens_cache_read=2000000, tokens_cache_write=50000;
         UPDATE session_message SET data=json_set(data,
             '$.tokens.input',1000000,'$.tokens.output',100000,
             '$.tokens.reasoning',10000,'$.tokens.cache.read',2000000,
             '$.tokens.cache.write',50000);",
    )
    .unwrap();
    for cols in [80, 100, 120, 160] {
        let mut command = f.command();
        command
            .args(BASE)
            .env("TERM", "xterm")
            .env_remove("NO_COLOR");
        let text = super::chart::pty(command, cols);
        assert!(text.contains('\x1b'), "missing ANSI at width {cols}");
        assert!(text.contains("▂▅▇"), "missing Unicode at width {cols}");
        let plain = strip_ansi(&text);
        for line in plain.lines() {
            assert!(
                line.chars().count() <= usize::from(cols),
                "line exceeds {cols}: {line:?}"
            );
        }
        let chart_width = if cols > 80 {
            usize::from(cols) - 32
        } else {
            48
        };
        let mut legend_lines = 0;
        for line in plain.lines() {
            let left: String = line.chars().skip(2).take(chart_width).collect();
            if left.contains('%') && (left.contains("Codex") || left.contains("OpenCode")) {
                legend_lines += 1;
            }
            let right: String = line.chars().skip(2 + chart_width + 3).collect();
            assert!(
                !(right.contains('%') && (right.contains("Codex") || right.contains("OpenCode"))),
                "share legend overflowed into right column: {line:?}"
            );
        }
        assert!(legend_lines > usize::from(cols == 80), "{plain}");
        assert!(plain.lines().all(|line| !line.contains("LOCAL")));
    }
}

#[test]
fn global_options_work_without_a_subcommand_and_local_conflicts_with_remote() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let output = f.run(&[
        "--json",
        "--agent",
        "codex",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["command"], "overview");
    assert_eq!(value["agents"].as_array().unwrap().len(), 1);
    assert!(value.get("remote").is_none());
    let output = f.run(&[
        "--agent",
        "codex",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
        "--no-color",
    ]);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("AgentUsage v"));
    assert!(flat.contains("# Codex 120 ~"), "{text}");
    for args in [
        &["--local", "--remote", "--json"][..],
        &["daily", "--local", "--remote", "--json"],
    ] {
        let output = f.network_command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn dashboard_days_ranges_and_chart_alias_share_the_same_vista_visualization() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    let common = ["--to", "2025-01-03", "--timezone", "utc", "--no-color"];
    let default = f.command().args(common).output().unwrap();
    let explicit = f
        .command()
        .args(common)
        .args(["--days", "7"])
        .output()
        .unwrap();
    assert_eq!(default.status.code(), Some(1));
    assert_eq!(default.stdout, explicit.stdout);
    let default_text = String::from_utf8(default.stdout).unwrap();
    assert!(default_text.contains("last 7 days"));
    assert!(default_text.contains("Breakdown  /  7 days"));
    assert!(default_text.contains("28 Dec 2024-03 Jan 2025"));

    for (days, start) in [
        ("7", "28 Dec 2024"),
        ("30", "05 Dec 2024"),
        ("60", "05 Nov 2024"),
        ("90", "06 Oct 2024"),
    ] {
        let overview = f
            .command()
            .args(common)
            .args(["--days", days])
            .output()
            .unwrap();
        assert_eq!(overview.status.code(), Some(1));
        let text = String::from_utf8(overview.stdout.clone()).unwrap();
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains(&format!("last {days} days")), "{text}");
        assert!(flat.contains(&format!("Breakdown / {days} days")), "{text}");
        assert!(text.contains(start), "{text}");
        assert!(text.contains("Subscription quota"));

        let alias = f
            .command()
            .args(["chart"])
            .args(common)
            .args(["--days", days])
            .output()
            .unwrap();
        assert_eq!(alias.status.code(), Some(1));
        assert_eq!(alias.stdout, overview.stdout);
    }

    let cached = f
        .command()
        .args(["chart", "--metric", "cached"])
        .args(common)
        .args(["--days", "30"])
        .output()
        .unwrap();
    assert_eq!(cached.status.code(), Some(1));
    let cached_text = String::from_utf8(cached.stdout).unwrap();
    assert!(cached_text.contains("cached tokens"));
    assert!(cached_text.contains("Breakdown  /  30 days"));

    for args in [
        &["--days", "8"][..],
        &["chart", "--days", "8"],
        &["daily", "--days", "7"],
        &["setup", "opencode", "--days", "7"],
    ] {
        let output = f.command().args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }

    let output = f
        .command()
        .args(["--days", "7", "--json"])
        .args(["--to", "2025-01-03", "--timezone", "utc"])
        .output()
        .unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["rows"].as_array().unwrap().len(), 30);
}

#[test]
fn stacked_chart_bars_and_provider_surfaces_use_vista_colors() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    let mut command = f.command();
    command
        .args([
            "overview",
            "--to",
            "2025-01-03",
            "--timezone",
            "utc",
            "--days",
            "30",
        ])
        .env("TERM", "xterm")
        .env("COLUMNS", "80")
        .env_remove("NO_COLOR");
    let text = super::chart::pty(command, 80);
    let chart_rows: Vec<_> = text
        .lines()
        .filter(|line| line.contains('│') && line.contains('█'))
        .collect();
    assert!(!chart_rows.is_empty());
    let chart = chart_rows.join("\n");
    assert!(chart.contains("\x1b[38;2;93;231;202m"), "{text}");
    assert!(chart.contains("\x1b[38;2;186;166;255m"), "{text}");
    assert!(text.contains("\x1b[38;2;93;231;202m"));
    assert!(text.contains("\x1b[38;2;186;166;255m"));
}

#[test]
fn wide_terminals_spread_long_range_charts_across_available_width() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    for days in [30, 60, 90] {
        let narrow = f
            .command()
            .args(BASE)
            .args(["--days", &days.to_string(), "--no-color"])
            .env("COLUMNS", "80")
            .output()
            .unwrap();
        let wide = f
            .command()
            .args(BASE)
            .args(["--days", &days.to_string(), "--no-color"])
            .env("COLUMNS", "120")
            .output()
            .unwrap();
        let narrow = String::from_utf8(narrow.stdout).unwrap();
        let wide = String::from_utf8(wide.stdout).unwrap();
        let baseline = |text: &str| {
            text.lines()
                .find(|line| line.contains("+---") || line.contains("└──"))
                .unwrap()
                .chars()
                .count()
        };
        assert!(baseline(&wide) > baseline(&narrow) + 20, "{wide}");
        assert!(baseline(&wide) >= 90, "{wide}");
        assert!(
            wide.lines().all(|line| line.chars().count() <= 120),
            "{wide}"
        );
        // Aggregated bars spread across the chart rather than bunching in one corner.
        let plot = wide
            .lines()
            .find(|line| line.contains(" |") && line.find('#').is_some_and(|index| index > 30))
            .unwrap();
        let first = plot.find('#').unwrap();
        assert!(first > 30, "{plot:?}");
    }
}

#[test]
fn loading_spinner_appears_only_for_interactive_reports() {
    use std::{
        fs,
        io::Read,
        os::fd::FromRawFd,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };

    fn pty_report(mut command: Command) -> String {
        let mut master = -1;
        let mut slave = -1;
        let size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: openpty initializes both descriptors on success.
        let (mut master, slave) = unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &size
                ),
                0
            );
            (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
        };
        let stdout = slave.try_clone().unwrap();
        let mut child = command
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(slave))
            .spawn()
            .unwrap();
        drop(command);
        let mut output = Vec::new();
        let _ = master.read_to_end(&mut output);
        let _ = child.wait();
        String::from_utf8_lossy(&output).into_owned()
    }

    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let mut local_command = f.command();
    local_command.args([
        "overview",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
        "--no-color",
    ]);
    let local = pty_report(local_command);
    assert!(local.contains("Scanning local usage..."), "{local}");
    assert!(local.contains("AgentUsage v"));

    let mut json = f.network_command();
    json.args([
        "--local",
        "--json",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
    ]);
    let json = pty_report(json);
    assert!(!json.contains("Scanning local usage"));
    assert!(!json.contains("Loading usage and quotas"));
    assert!(json.contains("\"command\""));

    let script = f.0.join("slow-codex");
    fs::write(&script, "#!/bin/sh\nsleep 0.25\nexit 1\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    let mut remote = f.network_command();
    remote.env("AGENTUSAGE_CODEX_BIN", &script).args([
        "overview",
        "--agent",
        "codex",
        "--to",
        "2025-01-03",
        "--timezone",
        "utc",
        "--no-color",
    ]);
    let remote = pty_report(remote);
    assert!(remote.contains("Loading usage and quotas..."), "{remote}");
    assert!(remote.contains("AgentUsage v"));
}
