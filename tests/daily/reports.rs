use chrono::{Days, Utc};
use serde_json::{Value, json};

use super::{FIXTURE, Fixture, opencode::database};

fn run(fixture: &Fixture, command: &str, args: &[&str], exit: i32) -> Value {
    let mut command_args = vec![command, "--json", "--timezone", "utc"];
    command_args.extend_from_slice(args);
    let output = fixture.run(&command_args);
    assert_eq!(output.status.code(), Some(exit));
    assert!(output.stderr.is_empty());
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["command"], command);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("SYNTHETIC_PRIVATE_SENTINEL"));
    json
}

#[test]
fn calendar_groups_clip_boundaries_and_keep_gaps_and_zero() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01", "2024-12-29")
            .replace("2025-01-03", "2025-01-01"),
    );
    let args = [
        "--agent",
        "codex",
        "--from",
        "2024-12-29",
        "--to",
        "2025-02-01",
    ];
    let week = run(&f, "weekly", &args, 1);
    let rows = week["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(
        rows[0]["key"],
        json!({"from":"2024-12-29","to":"2024-12-29","in_progress":false})
    );
    assert_eq!(rows[0]["metrics"]["total"], 120);
    assert_eq!(rows[0]["coverage"], "complete");
    assert_eq!(rows[1]["key"]["from"], "2024-12-30");
    assert_eq!(rows[1]["key"]["to"], "2025-01-05");
    assert_eq!(rows[1]["metrics"]["total"], 0);
    assert!(rows[1]["cache_hit_ratio"].is_null());
    assert_eq!(rows[1]["coverage"], "partial");
    assert_eq!(rows[2]["coverage"], "unavailable");
    assert!(rows[2]["metrics"]["total"].is_null());
    assert_eq!(rows[5]["key"]["to"], "2025-02-01");
    let month = run(&f, "monthly", &args, 1);
    assert_eq!(month["rows"][0]["key"]["to"], "2024-12-31");
    assert_eq!(month["rows"][1]["key"]["from"], "2025-01-01");
    assert_eq!(month["rows"][1]["key"]["to"], "2025-01-31");
    assert_eq!(month["rows"][2]["key"]["from"], "2025-02-01");
    assert_eq!(month["rows"][2]["key"]["to"], "2025-02-01");
}

#[test]
fn all_reports_honor_filters_and_keep_whole_scan_residuals() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=11")
        .unwrap();
    for command in ["daily", "weekly", "monthly", "sessions", "models", "agents"] {
        let r = run(
            &f,
            command,
            &[
                "--agent",
                "opencode",
                "--model",
                "example",
                "--model",
                "another",
                "--from",
                "2025-01-01",
                "--to",
                "2025-01-01",
            ],
            1,
        );
        assert_eq!(r["sources"].as_array().unwrap().len(), 1);
        assert_eq!(r["rows"][0]["metrics"]["total"], 23);
        assert_eq!(r["rows"][0]["coverage"], "partial");
        assert_eq!(
            r["rows"][0]["cache_hit_ratio"],
            json!({"numerator":7,"denominator":18})
        );
        assert_eq!(r["unattributed"][0]["metrics"]["total"], 1);
        let empty = run(
            &f,
            command,
            &["--agent", "opencode", "--model", "absent"],
            1,
        );
        if matches!(command, "daily" | "weekly" | "monthly") {
            let rows = empty["rows"].as_array().unwrap();
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|row| row["coverage"] == "unavailable"));
        } else {
            assert_eq!(empty["rows"], json!([]));
        }
        assert_eq!(empty["coverage"], "unavailable");
        assert_eq!(empty["unattributed"], r["unattributed"]);
        let filtered_date = run(
            &f,
            command,
            &[
                "--agent",
                "opencode",
                "--model",
                "example",
                "--from",
                "2025-01-02",
            ],
            1,
        );
        assert_eq!(filtered_date["rows"], json!([]));
        assert_eq!(filtered_date["from"], "2025-01-02");
        assert_eq!(filtered_date["to"], Value::Null);
        let before = run(
            &f,
            command,
            &["--agent", "opencode", "--to", "2024-12-31"],
            1,
        );
        if matches!(command, "daily" | "weekly" | "monthly") {
            let rows = before["rows"].as_array().unwrap();
            assert!(!rows.is_empty());
            assert!(rows.iter().all(|row| row["coverage"] == "unavailable"));
        } else {
            assert_eq!(before["rows"], json!([]));
        }
        if matches!(
            command,
            "daily" | "weekly" | "monthly" | "models" | "sessions"
        ) {
            assert_eq!(before["from"], "2024-12-02");
        } else {
            assert_eq!(before["from"], Value::Null);
        }
        assert_eq!(before["to"], "2024-12-31");
    }
    let r = run(
        &f,
        "sessions",
        &["--model", "example", "--to", "2025-01-03"],
        1,
    );
    assert_eq!(
        r["rows"][0]["key"],
        json!({"agent":"opencode","session":"s2"})
    );
    assert_eq!(r["unattributed"][0]["session"], "s2");
}

#[test]
fn categorical_models_merge_across_agents_and_use_weighted_cache_hits() {
    let f = Fixture::new();
    let db = database(&f);
    f.write(
        "sessions",
        &FIXTURE
            .replace("synthetic-model", "example")
            .replace("synthetic-provider", "test"),
    );
    let r = run(&f, "models", &["--to", "2025-01-03"], 0);
    assert_eq!(r["rows"].as_array().unwrap().len(), 1);
    assert_eq!(
        r["rows"][0]["key"],
        json!({"provider":"test","model":"example"})
    );
    assert_eq!(r["rows"][0]["metrics"]["total"], 143);
    assert_eq!(
        r["rows"][0]["cache_hit_ratio"],
        json!({"numerator":67,"denominator":118})
    );
    let r = run(&f, "agents", &[], 0);
    assert_eq!(r["rows"][0]["key"], json!({"agent":"codex"}));
    assert_eq!(r["rows"][1]["key"], json!({"agent":"opencode"}));
    db.execute_batch("UPDATE session_message SET data=json_remove(data,'$.model')")
        .unwrap();
    let r = run(&f, "models", &["--to", "2025-01-03"], 0);
    assert_eq!(r["rows"][1]["key"], json!({"provider":null,"model":null}));
    let r = run(
        &f,
        "models",
        &["--model", "example", "--to", "2025-01-03"],
        0,
    );
    assert_eq!(r["rows"].as_array().unwrap().len(), 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 120);
}

#[test]
fn models_terminal_renders_chart_legend_and_optional_breakdown() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=11")
        .unwrap();
    for width in [32usize, 48, 80, 120] {
        let output = f
            .command()
            .env("COLUMNS", width.to_string())
            .args([
                "models",
                "--timezone",
                "utc",
                "--to",
                "2025-01-03",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(!text.contains('\x1b'));
        assert!(!text.contains("SYNTHETIC_PRIVATE_SENTINEL"));
        assert!(
            text.lines().all(|line| line.chars().count() <= width),
            "width {width}: {text}"
        );
        assert!(text.contains(concat!("AgentUsage v", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains("UTC"));
        assert!(text.contains("Partial coverage"));
        assert!(!text.contains("Breakdown"), "{text}");
        assert!(!text.contains("Cache hit"), "{text}");
        assert!(!text.contains("Reported costs"), "{text}");
        if width >= 48 {
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains("143 ~ tokens / 2 models"), "{text}");
            assert!(text.contains("Token share"));
            assert!(!text.contains("cube-root scale"));
            assert!(text.contains("synthetic-provider"));
            assert!(text.contains("test / example"));
            if width >= 120 {
                assert!(text.contains("synthetic-provider / synthetic-model"));
            }
            if width >= 80 {
                assert!(
                    text.lines().any(|line| {
                        line.contains("synthetic-provider") && line.contains("test / example")
                    }),
                    "{text}"
                );
            }
            assert!(
                text.lines()
                    .any(|line| line.contains(" |") && line.contains('#')),
                "{text}"
            );
            assert!(text.contains("+---"), "{text}");
            for label in [
                "Subscription quota",
                "unavailable | local mode",
                "shares use known totals",
            ] {
                assert!(flat.contains(label), "{label:?} missing in {text}");
            }
        }
    }
    for width in [32usize, 80, 120] {
        let output = f
            .command()
            .env("COLUMNS", width.to_string())
            .args([
                "models",
                "--timezone",
                "utc",
                "--to",
                "2025-01-03",
                "--breakdown",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.lines().all(|line| line.chars().count() <= width),
            "width {width}: {text}"
        );
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(text.contains("Breakdown"), "{text}");
        for label in [
            "Input",
            "Cached",
            "Cache write",
            "Output",
            "Reasoning",
            "Cache hit",
        ] {
            assert!(flat.contains(label), "{label:?} missing in {text}");
        }
        if width >= 80 {
            assert!(
                text.lines().any(|line| line.matches("Input").count() >= 2),
                "{text}"
            );
        }
    }
    let codex_only = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "models",
            "--timezone",
            "utc",
            "--agent",
            "codex",
            "--to",
            "2025-01-03",
            "--breakdown",
            "--no-color",
        ])
        .output()
        .unwrap();
    let codex_only = String::from_utf8(codex_only.stdout).unwrap();
    assert!(codex_only.contains("Cache hit"), "{codex_only}");
    assert!(!codex_only.contains("Cache write"), "{codex_only}");
    let verbose = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "models",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--verbose",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(verbose.stdout).unwrap();
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("Codex scan"), "{text}");
    assert!(flat.contains("OpenCode scan"), "{text}");
    assert!(flat.contains("Unattributed usage"), "{text}");
    assert!(flat.contains("1 tokens"), "{text}");
    assert!(!text.contains("Breakdown"), "{text}");

    for flags in [&["--json", "--breakdown"][..], &["--json", "--costs"]] {
        let conflict = f.run(&[&["models"][..], flags].concat());
        assert_eq!(conflict.status.code(), Some(2));
        assert!(conflict.stdout.is_empty());
    }
    let combined = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "models",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--breakdown",
            "--costs",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(combined.status.code(), Some(1));
    let combined = String::from_utf8(combined.stdout).unwrap();
    assert!(combined.contains("Breakdown"), "{combined}");
    assert!(!combined.contains("Reported costs"), "{combined}");
}

#[test]
fn models_chart_uses_cube_root_scale_when_one_model_dominates() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace("\"input_tokens\":100", "\"input_tokens\":100000")
            .replace("\"total_tokens\":120", "\"total_tokens\":100020"),
    );
    let _db = database(&f);
    let output = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "models",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("cube-root scale"), "{text}");
    assert!(
        text.lines().all(|line| line.chars().count() <= 80),
        "{text}"
    );
    let chart = text.split("Subscription quota").next().unwrap();
    let chart = chart.split("Token share").nth(1).unwrap();
    assert!(
        chart
            .lines()
            .any(|line| line.contains('|') && line.contains('=')),
        "{text}"
    );
}

#[test]
fn models_default_to_last_30_days_and_support_days_window() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let recent = (today - Days::new(10)).format("%Y-%m-%d").to_string();
    let older = (today - Days::new(40)).format("%Y-%m-%d").to_string();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01", &recent)
            .replace("2025-01-03", &older),
    );
    let default = run(&f, "models", &["--agent", "codex"], 0);
    assert_eq!(default["rows"][0]["metrics"]["total"], 120);
    assert_eq!(
        default["from"],
        (today - Days::new(29)).format("%Y-%m-%d").to_string()
    );
    assert_eq!(default["to"], today.format("%Y-%m-%d").to_string());

    let shorter = run(&f, "models", &["--agent", "codex", "--days", "7"], 1);
    assert_eq!(shorter["rows"], json!([]));
    assert_eq!(
        shorter["from"],
        (today - Days::new(6)).format("%Y-%m-%d").to_string()
    );
    assert_eq!(shorter["to"], today.format("%Y-%m-%d").to_string());

    let wider = run(&f, "models", &["--agent", "codex", "--days", "60"], 0);
    assert_eq!(wider["rows"][0]["metrics"]["total"], 120);
    assert_eq!(
        wider["from"],
        (today - Days::new(59)).format("%Y-%m-%d").to_string()
    );

    let anchored = run(
        &f,
        "models",
        &["--agent", "codex", "--days", "7", "--to", &recent],
        0,
    );
    assert_eq!(anchored["rows"][0]["metrics"]["total"], 120);
    assert_eq!(
        anchored["from"],
        (today - Days::new(16)).format("%Y-%m-%d").to_string()
    );
    assert_eq!(anchored["to"], recent);

    let conflict = f.run(&[
        "models",
        "--json",
        "--agent",
        "codex",
        "--from",
        "2025-01-01",
        "--days",
        "7",
    ]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(conflict.stdout.is_empty());
}

#[test]
fn sessions_terminal_renders_chart_breakdown_and_table() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_input=11")
        .unwrap();
    for width in [32usize, 48, 80, 120] {
        let output = f
            .command()
            .env("COLUMNS", width.to_string())
            .args([
                "sessions",
                "--timezone",
                "utc",
                "--to",
                "2025-01-03",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.lines().all(|line| line.chars().count() <= width),
            "width {width}: {text}"
        );
        assert!(text.contains("Token share"), "{text}");
        assert!(!text.contains("Breakdown"), "{text}");
        assert!(!text.contains("Group"), "{text}");
        assert!(text.contains("Subscription quota"), "{text}");
        assert!(text.contains("unavailable | local mode"), "{text}");
        if width >= 80 {
            assert!(text.contains("143 ~ tokens  /  2 sessions"), "{text}");
            assert!(text.contains("codex s1"), "{text}");
            assert!(text.contains("opencode s2"), "{text}");
            assert!(
                text.lines()
                    .any(|line| line.contains(" |") && line.contains('#')),
                "{text}"
            );
        }
    }
    let breakdown = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "sessions",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--breakdown",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(breakdown.status.code(), Some(1));
    let text = String::from_utf8(breakdown.stdout).unwrap();
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("Breakdown"), "{text}");
    for label in [
        "Input",
        "Cached",
        "Cache write",
        "Output",
        "Reasoning",
        "Cache hit",
    ] {
        assert!(flat.contains(label), "{label:?} missing in {text}");
    }
    assert!(
        text.lines().any(|line| line.matches("Input").count() >= 2),
        "{text}"
    );

    let table = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "sessions",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--table",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(table.status.code(), Some(1));
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.contains("Group"), "{text}");
    assert!(text.contains("codex s1"), "{text}");
    assert!(text.contains("opencode s2"), "{text}");
    assert!(text.contains("Cache hit"), "{text}");
    assert!(!text.contains("Token share"), "{text}");

    for flags in [
        &["--json", "--breakdown"][..],
        &["--json", "--table"],
        &["--local", "--breakdown", "--table"],
    ] {
        let conflict = f.run(&[&["sessions"][..], flags].concat());
        assert_eq!(conflict.status.code(), Some(2));
        assert!(conflict.stdout.is_empty());
    }
}

#[test]
fn sessions_chart_shows_latest_twenty_and_table_keeps_all() {
    let f = Fixture::new();
    for index in 0..25 {
        let id = format!("00000000-0000-4000-8000-{:012}", index + 1);
        let data = FIXTURE
            .replace("00000000-0000-4000-8000-000000000001", &id)
            .replace("synthetic-response", &format!("synthetic-response-{index}"))
            .replace(
                "2025-01-01T23:59:59.999Z",
                &format!("2025-01-01T00:00:{index:02}.000Z"),
            )
            .replace(
                "2025-01-03T00:00:00.001Z",
                &format!("2025-01-01T00:01:{index:02}.000Z"),
            );
        f.write_named(
            "sessions",
            &format!("rollout-2025-01-01T00-00-00-{id}.jsonl"),
            &data,
        );
    }
    let output = f
        .command()
        .env("COLUMNS", "120")
        .args([
            "sessions",
            "--local",
            "--agent",
            "codex",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("3K tokens  /  25 sessions"), "{text}");
    assert!(text.contains("Token share  /  20 sessions"), "{text}");
    assert!(
        text.contains("Showing latest 20 of 25 sessions; use --table for all."),
        "{text}"
    );
    assert!(text.contains("codex s25"), "{text}");
    assert!(text.contains("codex s6"), "{text}");
    assert!(!text.contains("codex s5 "), "{text}");

    let table = f
        .command()
        .env("COLUMNS", "120")
        .args([
            "sessions",
            "--local",
            "--agent",
            "codex",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--table",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(table.status.code(), Some(0));
    let table = String::from_utf8(table.stdout).unwrap();
    assert_eq!(
        table
            .lines()
            .filter(|line| line.starts_with("codex s") && !line.starts_with("codex scan"))
            .count(),
        25
    );
    assert!(table.contains("codex s1 "), "{table}");
    assert!(table.contains("codex s25 "), "{table}");
}

#[test]
fn sessions_default_to_last_30_days_and_support_days_window() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let recent = (today - Days::new(10)).format("%Y-%m-%d").to_string();
    let older = (today - Days::new(40)).format("%Y-%m-%d").to_string();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01", &recent)
            .replace("2025-01-03", &older),
    );
    let default = run(&f, "sessions", &["--agent", "codex"], 0);
    assert_eq!(default["rows"][0]["metrics"]["total"], 120);
    assert_eq!(
        default["from"],
        (today - Days::new(29)).format("%Y-%m-%d").to_string()
    );
    let shorter = run(&f, "sessions", &["--agent", "codex", "--days", "7"], 1);
    assert_eq!(shorter["rows"], json!([]));
    assert_eq!(
        shorter["from"],
        (today - Days::new(6)).format("%Y-%m-%d").to_string()
    );
    let wider = run(&f, "sessions", &["--agent", "codex", "--days", "60"], 0);
    assert_eq!(wider["rows"][0]["metrics"]["total"], 120);
    assert_eq!(
        wider["from"],
        (today - Days::new(59)).format("%Y-%m-%d").to_string()
    );
}

#[test]
fn calendar_reports_render_views_flags_and_default_window() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let _db = database(&f);
    for width in [48usize, 80, 120] {
        let output = f
            .command()
            .env("COLUMNS", width.to_string())
            .args([
                "daily",
                "--timezone",
                "utc",
                "--to",
                "2025-01-03",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(
            text.lines().all(|line| line.chars().count() <= width),
            "width {width}: {text}"
        );
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("143 ~ tokens / 30 days"), "{text}");
        assert!(text.contains("Token share"), "{text}");
        assert!(text.contains("2025-01-01"), "{text}");
        assert!(text.contains("Agents"), "{text}");
        assert!(text.contains("# Codex"), "{text}");
        assert!(text.contains("+ OpenCode"), "{text}");
        assert!(!text.contains("Breakdown"), "{text}");
        assert!(!text.contains("Reported costs"), "{text}");
        assert!(!text.contains("cube-root scale"), "{text}");
        if width >= 80 {
            let chart = text.split("Agents").next().unwrap();
            assert!(
                chart
                    .lines()
                    .any(|line| line.contains('|') && line.contains('#')),
                "{text}"
            );
            assert!(
                chart
                    .lines()
                    .any(|line| line.contains('|') && line.contains('+')),
                "{text}"
            );
        }
    }
    let json = run(
        &f,
        "daily",
        &[
            "--agent",
            "codex",
            "--agent",
            "opencode",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-01",
        ],
        0,
    );
    assert!(json["rows"][0].get("agents").is_none());
    for command in ["weekly", "monthly"] {
        let output = f
            .command()
            .env("COLUMNS", "80")
            .args([
                command,
                "--timezone",
                "utc",
                "--to",
                "2025-01-03",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Token share"), "{command}: {text}");
        assert!(
            text.contains(if command == "weekly" {
                "5 weeks"
            } else {
                "2 months"
            }),
            "{command}: {text}"
        );
    }

    let breakdown = f
        .command()
        .env("COLUMNS", "80")
        .args([
            "daily",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--breakdown",
            "--no-color",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(breakdown.stdout).unwrap();
    assert!(text.contains("Breakdown"), "{text}");
    assert!(text.contains("Input"), "{text}");
    assert!(text.contains("Cache hit"), "{text}");

    let costs = f
        .command()
        .args([
            "daily",
            "--local",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--breakdown",
            "--costs",
            "--no-color",
        ])
        .output()
        .unwrap();
    assert_eq!(costs.status.code(), Some(1));

    let table = f
        .command()
        .args([
            "daily",
            "--timezone",
            "utc",
            "--to",
            "2025-01-03",
            "--table",
            "--no-color",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8(table.stdout).unwrap();
    assert!(text.contains("daily token usage"), "{text}");
    assert!(text.contains("Group"), "{text}");
    assert!(!text.contains("Token share"), "{text}");

    for flags in [
        &["--json", "--breakdown"][..],
        &["--json", "--table"],
        &["--json", "--costs"],
        &["--local", "--breakdown", "--table"],
        &["--local", "--from", "2025-01-01", "--days", "7"],
    ] {
        let conflict = f.run(&[&["daily"][..], flags].concat());
        assert_eq!(conflict.status.code(), Some(2), "{flags:?}");
        assert!(conflict.stdout.is_empty());
    }
}

#[test]
fn calendar_default_to_last_30_days_and_support_days_window() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let recent = (today - Days::new(10)).format("%Y-%m-%d").to_string();
    let older = (today - Days::new(40)).format("%Y-%m-%d").to_string();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01", &recent)
            .replace("2025-01-03", &older),
    );
    let default = run(&f, "daily", &["--agent", "codex"], 1);
    assert_eq!(
        default["from"],
        (today - Days::new(29)).format("%Y-%m-%d").to_string()
    );
    assert_eq!(default["to"], today.format("%Y-%m-%d").to_string());
    let row = default["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"]["from"] == recent)
        .unwrap();
    assert_eq!(row["metrics"]["total"], 120);

    let shorter = run(&f, "daily", &["--agent", "codex", "--days", "7"], 1);
    assert_eq!(shorter["rows"].as_array().unwrap().len(), 7);
    assert_eq!(
        shorter["from"],
        (today - Days::new(6)).format("%Y-%m-%d").to_string()
    );
    let wider = run(&f, "daily", &["--agent", "codex", "--days", "60"], 1);
    assert_eq!(wider["rows"].as_array().unwrap().len(), 60);
    assert_eq!(
        wider["from"],
        (today - Days::new(59)).format("%Y-%m-%d").to_string()
    );
}

#[test]
fn weekly_dates_use_local_midnight_with_daylight_saving() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01T23:59:59.999Z", "2025-03-10T03:59:59.999Z")
            .replace("2025-01-03T00:00:00.001Z", "2025-03-10T04:00:00.001Z"),
    );
    for (tz, total) in [("local", 0), ("utc", 120)] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_agentusage"))
            .env("CODEX_HOME", &f.0)
            .env("TZ", "America/New_York")
            .args([
                "weekly",
                "--local",
                "--json",
                "--agent",
                "codex",
                "--timezone",
                tz,
                "--from",
                "2025-03-10",
                "--to",
                "2025-03-10",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let r: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(r["rows"][0]["metrics"]["total"], total);
    }
}

#[test]
fn large_json_counts_remain_exact_and_terminal_counts_are_aligned() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace("\"input_tokens\":100", "\"input_tokens\":9007199254740993")
            .replace("\"total_tokens\":120", "\"total_tokens\":9007199254741013"),
    );
    let r = run(&f, "agents", &["--agent", "codex"], 0);
    assert_eq!(
        r["rows"][0]["metrics"]["total"].as_u64(),
        Some(9_007_199_254_741_013)
    );
    assert_eq!(
        r["rows"][0]["cache_hit_ratio"]["denominator"].as_u64(),
        Some(9_007_199_254_740_993)
    );
    let out = f.run(&["agents", "--agent", "codex"]);
    let text = String::from_utf8(out.stdout).unwrap();
    let head = text.lines().find(|line| line.starts_with("Group")).unwrap();
    let row = text
        .lines()
        .find(|line| line.starts_with("codex "))
        .unwrap();
    let amount = "9,007,199,254,741,013";
    assert_eq!(
        head.find("Total").unwrap() + "Total".len(),
        row.find(amount).unwrap() + amount.len()
    );
}

#[test]
fn rejects_excessive_explicit_and_inferred_calendar_ranges_before_output() {
    let f = Fixture::new();
    f.write(
        "sessions",
        &FIXTURE
            .replace("2025-01-01", "0001-01-01")
            .replace("2025-01-03", "9999-12-31"),
    );
    for command in ["daily", "weekly", "monthly"] {
        let bounds = ["--from", "0001-01-01", "--to", "9999-12-31"];
        let out = f
            .command()
            .args([
                command,
                "--local",
                "--agent",
                "codex",
                "--timezone",
                "utc",
                "--json",
            ])
            .args(bounds)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("calendar rows"));
    }
    let r = run(&f, "agents", &["--agent", "codex"], 0);
    assert_eq!(r["from"], "0001-01-01");
    assert_eq!(r["to"], "9999-12-31");
}

#[test]
fn calendar_years_stay_within_four_digits_including_chart_start() {
    let f = Fixture::new();
    for args in [
        ["daily", "--from", "0000-01-01"],
        ["chart", "--to", "0000-01-01"],
        ["chart", "--to", "0001-01-06"],
        ["weekly", "--to", "10000-01-01"],
    ] {
        let out = f.run(&args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
    for end in ["0001-01-07", "9999-12-31"] {
        let r = run(&f, "chart", &["--agent", "codex", "--to", end], 1);
        assert_eq!(r["rows"][6]["key"]["to"], end);
        assert_eq!(r["from"].as_str().unwrap().len(), 10);
    }
    f.write("sessions", &FIXTURE.replace("2025-01-03", "0000-01-01"));
    let r = f.report(&[], 1);
    assert_eq!(r["sources"][0]["reasons"], json!(["missing_time"]));
    assert_eq!(r["sources"][0]["excluded"], 1);
    assert_eq!(r["from"], "2025-01-01");
    assert_eq!(r["rows"][0]["metrics"]["total"], 120);
}
