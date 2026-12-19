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
        assert_eq!(empty["rows"], json!([]));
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
        assert_eq!(before["rows"], json!([]));
        assert_eq!(before["from"], Value::Null);
        assert_eq!(before["to"], "2024-12-31");
    }
    let r = run(&f, "sessions", &["--model", "example"], 1);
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
    let r = run(&f, "models", &[], 0);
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
    let r = run(&f, "models", &[], 0);
    assert_eq!(r["rows"][1]["key"], json!({"provider":null,"model":null}));
    let r = run(&f, "models", &["--model", "example"], 0);
    assert_eq!(r["rows"].as_array().unwrap().len(), 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 120);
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
        for bounds in [&[][..], &["--from", "0001-01-01", "--to", "9999-12-31"]] {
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
