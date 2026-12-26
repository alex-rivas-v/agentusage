use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::PathBuf,
    process::{Command, Output},
};

use chrono::{Days, Utc};
use serde_json::{Value, json};

use super::{FIXTURE, Fixture, opencode::database};

fn write_script(fixture: &Fixture, name: &str, body: &str) -> PathBuf {
    let path = fixture.0.join(name);
    fs::write(&path, body).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

fn remote_command(fixture: &Fixture) -> Command {
    let disabled = write_script(
        fixture,
        "opencode-disabled",
        r#"#!/bin/sh
case "$*" in
  *--standalone*limits*) printf '{"location":{},"data":null}' ;;
  *) exit 1 ;;
esac
"#,
    );
    let mut command = fixture.network_command();
    command
        .env_remove("AGENTUSAGE_CODEX_BIN")
        .env_remove("CODEX_BIN")
        .env_remove("AGENTUSAGE_CURL_BIN")
        .env_remove("OPENCODE_GO_API_KEY")
        .env_remove("OPENCODE_USAGE_KEY")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env("AGENTUSAGE_OPENCODE_BIN", disabled);
    command
}

fn run(command: &mut Command, exit: i32) -> (Value, String) {
    let output: Output = command.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(exit),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains("SENTINEL"));
    assert!(!stderr.contains("SENTINEL"));
    (serde_json::from_str(&stdout).unwrap(), stdout)
}

const CODEX_SUCCESS: &str = r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r line
IFS= read -r line
printf '%s\n' '{"id":2,"result":{"accountId":"SENTINEL_ACCOUNT","rateLimitsByLimitId":{"codex":{"limitId":"codex","planType":"plus","primary":{"usedPercent":25,"windowDurationMins":300,"resetsAt":4102444800},"secondary":{"usedPercent":50,"windowDurationMins":10080,"resetsAt":4102444800}}},"rateLimitResetCredits":{"availableCount":1,"credits":[{"id":"SENTINEL_RESET_ID","title":"SENTINEL"}]}}}'
IFS= read -r line
printf '%s\n' '{"id":3,"result":{"summary":{"lifetimeTokens":1110,"peakDailyTokens":999,"email":"SENTINEL_EMAIL"},"dailyUsageBuckets":[{"startDate":"2025-01-02","tokens":999},{"startDate":"2025-01-03","tokens":111}]}}'
IFS= read -r line || true
"#;

#[test]
fn codex_remote_replaces_local_overlap_and_reports_quota_and_history() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let codex = write_script(&f, "fake-codex", CODEX_SUCCESS);
    let mut command = remote_command(&f);
    command.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "daily",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--from",
        "2025-01-02",
        "--to",
        "2025-01-03",
        "--json",
    ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(!stdout.contains("SENTINEL"));
    let rows = json["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["metrics"]["total"], 999);
    assert_eq!(rows[0]["metrics"]["input"], Value::Null);
    assert_eq!(rows[0]["metrics"]["output"], Value::Null);
    assert_eq!(rows[0]["metrics"]["reported_total"], 999);
    assert_eq!(rows[1]["metrics"]["total"], 111);
    assert_ne!(rows[0]["metrics"]["total"], 120);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["agent"], "codex");
    assert_eq!(remote["bucket_timezone"], "undocumented");
    assert_eq!(json["remote"]["calendar"], "codex_native");
    assert_eq!(remote["provider"], "codex");
    assert_eq!(remote["integration"], "codex-app-server");
    assert_eq!(remote["provenance"], "remote");
    assert_eq!(remote["scope"], "account");
    assert_eq!(remote["remote_scope"], "account");
    assert_eq!(remote["fallback"], false);
    assert_eq!(remote["coverage"], "complete");
    assert_eq!(remote["quota_coverage"], "complete");
    assert_eq!(remote["plan"], "plus");
    assert_eq!(remote["lifetime_tokens"], 1110);
    assert_eq!(remote["quota"].as_array().unwrap().len(), 2);
    assert_eq!(remote["quota"][0]["label"], "5-hour");
    assert_eq!(remote["quota"][0]["remaining_percent"], 75.0);
    assert!(remote["quota"][0]["resets_at"].is_string());
    assert_eq!(remote["quota"][1]["label"], "Weekly");
    assert!(remote["freshness"].is_string());
    assert_eq!(remote["costs"], json!([]));
    assert_eq!(json["sources"][0]["coverage"], "complete");

    let mut gap_command = remote_command(&f);
    gap_command.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "daily",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--from",
        "2025-01-01",
        "--to",
        "2025-01-03",
        "--json",
    ]);
    let (gap_json, _) = run(&mut gap_command, 1);
    assert_eq!(gap_json["rows"][0]["coverage"], "unavailable");
    assert_eq!(gap_json["rows"][0]["metrics"]["total"], Value::Null);
    assert_eq!(gap_json["rows"][1]["metrics"]["total"], 999);
    assert_eq!(gap_json["rows"][2]["metrics"]["total"], 111);

    let mut chart_command = remote_command(&f);
    chart_command.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "chart",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--to",
        "2025-01-03",
        "--days",
        "7",
        "--json",
    ]);
    let (chart_json, _) = run(&mut chart_command, 1);
    assert_eq!(chart_json["summary"]["total"], 1110);
    assert_eq!(chart_json["remote"]["sources"][0]["lifetime_tokens"], 1110);
}

#[test]
fn codex_remote_dashboard_renders_quota_bars_and_fallback_labels() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let codex = write_script(&f, "fake-codex", CODEX_SUCCESS);
    let mut command = remote_command(&f);
    command.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "overview",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--to",
        "2025-01-09",
        "--no-color",
    ]);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.is_ascii() && !text.contains('\u{1b}'));
    assert!(text.contains("Subscription quota"));
    assert!(text.contains("Codex  remote · account") || text.contains("Codex  remote | account"));
    assert!(text.contains("75% left"));
    assert!(text.contains("resets "));
    assert!(text.contains("# Codex"));
    assert!(!text.contains("Input"));
    assert!(!text.contains("Cached"));
    assert!(!text.contains("Output"));
    assert!(!text.contains("Reasoning"));
    assert!(!text.contains("Cache hit"));
    assert!(!text.contains("SENTINEL"));

    let failing = write_script(&f, "fail-codex", "#!/bin/sh\nexit 1\n");
    let mut command = remote_command(&f);
    command.env("AGENTUSAGE_CODEX_BIN", failing).args([
        "overview",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--to",
        "2025-01-03",
        "--no-color",
    ]);
    let output = command.output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("local fallback"));
    assert!(text.contains("quota unavailable"));
    assert!(!text.contains("remote · account"));
}

#[test]
fn codex_remote_failure_falls_back_to_local_without_adding_remote_fields() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let failing = write_script(&f, "fail-codex", "#!/bin/sh\nexit 1\n");
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", failing)
        .args(["agents", "--remote", "--agent", "codex", "--json"]);
    let (json, _) = run(&mut command, 0);
    assert_eq!(json["rows"][0]["metrics"]["total"], 120);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["provenance"], "local");
    assert_eq!(remote["scope"], "device");
    assert_eq!(remote["fallback"], true);
    assert_eq!(remote["coverage"], "complete");
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "local_fallback")
    );
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "remote_unavailable")
    );
    assert_eq!(remote["quota"], json!([]));
}

#[test]
fn codex_models_fallback_preserves_remote_quota_without_remote_usage() {
    let f = Fixture::new();
    f.write("sessions", &FIXTURE.replace("synthetic-model", "example"));
    let marker = f.0.join("codex-models-ran");
    let body = CODEX_SUCCESS.replacen(
        "#!/bin/sh\n",
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        1,
    );
    let codex = write_script(&f, "marker-codex", &body);
    let mut command = remote_command(&f);
    command.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "models",
        "--remote",
        "--agent",
        "codex",
        "--to",
        "2025-01-03",
        "--json",
    ]);
    let (json, _) = run(&mut command, 0);
    assert!(marker.exists());
    assert_eq!(json["rows"][0]["key"]["model"], "example");
    assert_eq!(json["rows"][0]["metrics"]["total"], 120);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["provenance"], "local");
    assert_eq!(remote["scope"], "device");
    assert_eq!(remote["fallback"], true);
    assert_eq!(remote["coverage"], "complete");
    assert_eq!(remote["quota_coverage"], "complete");
    assert_eq!(remote["plan"], "plus");
    assert_eq!(remote["quota"].as_array().unwrap().len(), 2);
    assert_eq!(remote["quota"][0]["label"], "5-hour");
    assert_eq!(remote["quota"][0]["remaining_percent"], 75.0);
    let reasons = remote["reasons"].as_array().unwrap();
    assert!(
        reasons
            .iter()
            .any(|value| value == "remote_unsupported_dimension")
    );
    assert!(reasons.iter().any(|value| value == "local_fallback"));

    let mut dashboard = remote_command(&f);
    dashboard.env("AGENTUSAGE_CODEX_BIN", &codex).args([
        "models",
        "--remote",
        "--agent",
        "codex",
        "--timezone",
        "utc",
        "--to",
        "2025-01-03",
        "--no-color",
    ]);
    let output = dashboard.output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("Subscription quota"), "{text}");
    assert!(text.contains("75% left"), "{text}");
    assert!(text.contains("quota remote"), "{text}");
}

#[test]
fn opencode_oversized_response_is_bounded_and_falls_back_for_quota_only() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let body = opencode_script((today, yesterday));
    let oversized = body.replace(
        "  *go/v1/usage*)",
        "  *go/v1/usage*)\nhead -c 70000 /dev/zero | tr '\\0' 'A'\nprintf '__AGENTUSAGE_HTTP_STATUS__200'\n;;\n  *unused*)",
    );
    let curl = write_script(&f, "huge-curl", &oversized);
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(stdout.len() < 20_000);
    assert!(!stdout.contains("AAAAAAAAAA"));
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], false);
    assert_eq!(remote["quota"], json!([]));
    assert_eq!(remote["quota_coverage"], "unavailable");
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "remote_malformed")
    );
    assert_eq!(json["rows"][1]["metrics"]["total"], 197);
}

#[test]
fn local_mode_is_strictly_offline_and_never_echoes_environment() {
    let f = Fixture::new();
    f.write("sessions", FIXTURE);
    let marker_codex = f.0.join("codex-ran");
    let marker_curl = f.0.join("curl-ran");
    let codex = write_script(
        &f,
        "fake-codex",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker_codex.display()),
    );
    let curl = write_script(
        &f,
        "fake-curl",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker_curl.display()),
    );
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "OPENCODE_SENTINEL_KEY")
        .env("OPENCODE_USAGE_KEY", "OPENCODE_SENTINEL_USAGE")
        .args([
            "daily",
            "--local",
            "--agent",
            "codex",
            "--timezone",
            "utc",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-03",
            "--json",
        ]);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("OPENCODE_SENTINEL"));
    assert!(!text.contains("remote"));
    assert!(!marker_codex.exists());
    assert!(!marker_curl.exists());
}

fn opencode_script(dates: (chrono::NaiveDate, chrono::NaiveDate)) -> String {
    let (today, yesterday) = dates;
    format!(
        r#"#!/bin/sh
config=$(cat)
case "$config" in
  *console/api/v2/me*) printf '%s' '{{"permissions":"restricted","scopes":["usage:read"],"effective_role":"owner","credential":{{"kind":"personal_key","expires_at":null,"user":{{"email":"SENTINEL"}}}}}}__AGENTUSAGE_HTTP_STATUS__200' ;;
  *usage/export*)
cat <<'CSV'
day,user_type,user_id,user_name,provider,model,requests,input_tokens,output_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens,cost_micro_cents,cost_usd
{today},member,SENTINEL_USER,SENTINEL_EMAIL,opencode-go,model-a,2,100,20,50,10,5,1512334800,15.123348
{today},member,SENTINEL_USER,SENTINEL_EMAIL,opencode-go,model-a,1,10,2,0,0,0,100000000,1.00
{today},service_account,SENTINEL_SERVICE,SENTINEL_NAME,opencode,other-model,100,999999,999999,0,0,0,0,0.00
{yesterday},member,SENTINEL_USER,SENTINEL_EMAIL,opencode-go,model-b,1,10,5,0,0,0,0,0.00
CSV
printf '__AGENTUSAGE_HTTP_STATUS__200'
;;
  *go/v1/usage*)
cat <<'JSON'
{{"usage":{{"rolling":{{"status":"ok","percent":30,"resetsAt":"2026-12-17T15:00:00.000Z"}},"weekly":{{"status":"rate-limited","percent":100,"resetsAt":"2026-12-21T00:00:00.000Z"}},"monthly":{{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00.000Z"}}}}}}
JSON
printf '__AGENTUSAGE_HTTP_STATUS__200'
;;
  *) printf '__AGENTUSAGE_HTTP_STATUS__404' ;;
esac
"#
    )
}

#[test]
fn opencode_remote_filters_provider_aggregates_models_and_separates_costs() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let today_ms = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    let db = database(&f);
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let curl = write_script(&f, "fake-curl", &opencode_script((today, yesterday)));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, _) = run(&mut command, 0);
    let rows = json["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["metrics"]["total"], 15);
    assert_eq!(rows[1]["metrics"]["total"], 197);
    assert_eq!(rows[1]["metrics"]["input"], 175);
    assert_eq!(rows[1]["metrics"]["output"], 22);
    assert_eq!(rows[1]["metrics"]["cached_input"], 50);
    assert_eq!(rows[1]["metrics"]["cache_write"], 15);
    assert_eq!(rows[1]["metrics"]["reasoning"], Value::Null);
    assert_ne!(rows[1]["metrics"]["total"], 220);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["provider"], "opencode-go");
    assert_eq!(remote["integration"], "opencode-go-api");
    assert_eq!(remote["provenance"], "remote");
    assert_eq!(remote["scope"], "workspace");
    assert_eq!(remote["fallback"], false);
    assert_eq!(remote["quota_coverage"], "complete");
    assert_eq!(remote["quota"].as_array().unwrap().len(), 3);
    assert_eq!(remote["quota"][0]["label"], "Rolling");
    assert_eq!(remote["quota"][0]["remaining_percent"], 70.0);
    assert_eq!(remote["quota"][1]["label"], "Weekly");
    assert_eq!(remote["quota"][1]["remaining_percent"], 0.0);
    assert_eq!(remote["quota"][2]["label"], "Monthly");
    let costs = remote["costs"].as_array().unwrap();
    assert_eq!(costs.len(), 2);
    let today_cost = costs
        .iter()
        .find(|cost| cost["day"] == today.to_string())
        .unwrap();
    assert_eq!(today_cost["model"], "model-a");
    assert_eq!(today_cost["requests"], 3);
    assert_eq!(today_cost["cost_usd"], "16.123348");
    assert_eq!(today_cost["cost_micro_cents"], 1612334800u64);

    let mut gap_command = remote_command(&f);
    let day_before = today.checked_sub_days(Days::new(2)).unwrap();
    gap_command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &day_before.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (gap_json, _) = run(&mut gap_command, 1);
    assert_eq!(gap_json["rows"][0]["coverage"], "unavailable");
    assert_eq!(gap_json["rows"][0]["metrics"]["total"], Value::Null);
    assert_eq!(gap_json["rows"][1]["metrics"]["total"], 15);
    assert_eq!(gap_json["rows"][2]["metrics"]["total"], 197);

    let mut models_command = remote_command(&f);
    models_command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "models",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (models_json, _) = run(&mut models_command, 0);
    let model_rows = models_json["rows"].as_array().unwrap();
    assert_eq!(model_rows.len(), 2);
    assert_eq!(
        model_rows[0]["key"],
        json!({"provider":"opencode-go","model":"model-a"})
    );
    assert_eq!(model_rows[0]["metrics"]["total"], 197);
    assert_eq!(model_rows[1]["metrics"]["total"], 15);

    let mut models_terminal = remote_command(&f);
    models_terminal
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .env("COLUMNS", "80")
        .args([
            "models",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--breakdown",
            "--costs",
            "--no-color",
        ]);
    let output = models_terminal.output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.is_ascii() && !text.contains('\x1b'));
    assert!(
        text.lines().all(|line| line.chars().count() <= 80),
        "{text}"
    );
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(text.contains("Breakdown"), "{text}");
    assert!(flat.contains("Reported costs"), "{text}");
    assert!(flat.contains("provider-reported"), "{text}");
    assert!(flat.contains("Provider / model"), "{text}");
    assert!(flat.contains("Requests"), "{text}");
    assert!(flat.contains("Cost (USD)"), "{text}");
    assert!(flat.contains("opencode-go / model-a 3 16.12 USD"), "{text}");
    assert!(flat.contains("opencode-go / model-b 1 0.00 USD"), "{text}");
    assert!(
        text.find("opencode-go / model-a").unwrap() < text.find("opencode-go / model-b").unwrap()
    );
    assert!(!text.contains("SENTINEL"));

    let mut dashboard = remote_command(&f);
    dashboard
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "overview",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--to",
            &today.to_string(),
            "--no-color",
        ]);
    let output = dashboard.output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.is_ascii() && !text.contains('\u{1b}'));
    assert!(text.contains("Subscription quota"));
    assert!(
        text.contains("OpenCode Go  remote · workspace")
            || text.contains("OpenCode Go  remote | workspace")
    );
    assert!(text.contains("Rolling"));
    assert!(text.contains("Weekly"));
    assert!(text.contains("Monthly"));
    assert!(!text.contains("setup opencode"));
    assert!(text.contains("70% left"));
    assert!(text.contains("0% left"));
    assert!(text.contains("########----") && text.contains("------------"));
    assert!(text.contains("resets "));
    assert!(text.contains("Input") && text.contains("Cached"));
    assert!(text.contains("Cache write") && text.contains("Output"));
    assert!(text.contains("Cache hit"));
    assert!(!text.contains("Reasoning"));
    assert!(!text.contains("n/a"));
    assert!(!text.contains("SENTINEL"));
}

#[test]
fn opencode_remote_missing_auth_and_old_range_fall_back_without_double_counting() {
    let f = Fixture::new();
    let db = database(&f);
    let today = Utc::now().date_naive();
    let today_ms = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let marker = f.0.join("curl-ran");
    let curl_marker = write_script(
        &f,
        "curl-marker",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    let mut command = remote_command(&f);
    command.env("AGENTUSAGE_CURL_BIN", &curl_marker).args([
        "daily",
        "--remote",
        "--agent",
        "opencode",
        "--timezone",
        "utc",
        "--from",
        &today.to_string(),
        "--to",
        &today.to_string(),
        "--json",
    ]);
    let (json, _) = run(&mut command, 0);
    assert_eq!(json["rows"][0]["metrics"]["total"], 23);
    assert!(!marker.exists());
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], true);
    assert_eq!(remote["provenance"], "local");
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "missing_credentials")
    );

    let fail_auth = write_script(
        &f,
        "curl-auth",
        "#!/bin/sh\ncat >/dev/null\nprintf '__AGENTUSAGE_HTTP_STATUS__401'\n",
    );
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", fail_auth)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, _) = run(&mut command, 0);
    assert_eq!(json["rows"][0]["metrics"]["total"], 23);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], true);
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "auth_failed")
    );
    assert_eq!(remote["quota"], json!([]));

    let marker_old = f.0.join("curl-old-ran");
    let curl_old = write_script(
        &f,
        "curl-old",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker_old.display()),
    );
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", &curl_old)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-01",
            "--json",
        ]);
    let (json, _) = run(&mut command, 1);
    assert_eq!(json["rows"][0]["metrics"]["total"], Value::Null);
    assert!(!marker_old.exists());
    let remote = &json["remote"]["sources"][0];
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "remote_unsupported_range")
    );
}

const CODEX_CURRENT: &str = r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r line
IFS= read -r line
printf '%s\n' '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","planType":"plus","primary":{"usedPercent":25,"windowDurationMins":300,"resetsAt":4102444800},"secondary":null}}}}'
IFS= read -r line
printf '%s\n' '{"id":3,"result":{"summary":{"lifetimeTokens":__TOKENS__},"dailyUsageBuckets":[{"startDate":"__DAY__","tokens":__TOKENS__}]}}'
IFS= read -r line || true
"#;

fn codex_script(day: chrono::NaiveDate, tokens: u64) -> String {
    CODEX_CURRENT
        .replace("__DAY__", &day.to_string())
        .replace("__TOKENS__", &tokens.to_string())
}

fn today_timestamp() -> (chrono::NaiveDate, i64) {
    let today = Utc::now().date_naive();
    let millis = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    (today, millis)
}

#[test]
fn zero_argument_dashboard_uses_remote_usage_and_quota_with_local_fallback() {
    let f = Fixture::new();
    let (today, today_ms) = today_timestamp();
    let db = database(&f);
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let codex = write_script(&f, "current-codex", &codex_script(today, 777));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("TMPDIR", &f.0)
        .env("TZ", "UTC");
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains(concat!("AgentUsage v", env!("CARGO_PKG_VERSION"))));
    assert!(text.contains("Subscription quota"));
    assert!(text.contains("Codex") && text.contains("777"));
    assert!(text.contains("remote"));
    assert!(text.contains("local fallback"));
    assert!(text.contains("OpenCode") && text.contains("23"));
    assert!(text.contains("Enable global OpenCode usage: agentusage setup opencode"));
    assert!(!text.contains("SENTINEL"));
    assert!(!text.contains("n/a"));
}

#[test]
fn default_reporting_falls_back_per_provider_without_summing_overlap() {
    let f = Fixture::new();
    let (today, today_ms) = today_timestamp();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let local_codex = FIXTURE
        .replace(
            "2025-01-01T23:59:59.999Z",
            &format!("{today}T00:00:00.000Z"),
        )
        .replace(
            "2025-01-03T00:00:00.001Z",
            &format!("{today}T23:59:59.999Z"),
        );
    f.write("sessions", &local_codex);
    let db = database(&f);
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();

    let codex = write_script(&f, "current-codex", &codex_script(today, 777));
    let failing_opencode = write_script(&f, "failing-opencode-auth", &native_script(today, true));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("AGENTUSAGE_OPENCODE_BIN", &failing_opencode)
        .env("TMPDIR", &f.0)
        .args([
            "daily",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(!stdout.contains("SENTINEL"));
    assert_eq!(json["rows"][0]["metrics"]["total"], 800);
    assert_eq!(json["remote"]["calendar"], "mixed_by_date_label");
    assert_eq!(json["remote"]["sources"][1]["bucket_timezone"], "utc");
    let remote = json["remote"]["sources"].as_array().unwrap();
    assert_eq!(remote[0]["agent"], "codex");
    assert_eq!(remote[0]["provenance"], "remote");
    assert_eq!(remote[0]["fallback"], false);
    assert_eq!(remote[1]["agent"], "opencode");
    assert_eq!(remote[1]["provenance"], "local");
    assert_eq!(remote[1]["fallback"], true);
    let reasons = remote[1]["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|value| value == "usage_key_missing"));
    assert!(reasons.iter().any(|value| value == "missing_credentials"));

    let auth_codex = write_script(
        &f,
        "auth-codex",
        r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"id":1,"error":{"code":-32603,"message":"401 unauthorized SENTINEL"}}'
IFS= read -r line || true
"#,
    );
    let auto_opencode = write_script(&f, "automatic-opencode", &native_script(today, false));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &auth_codex)
        .env("AGENTUSAGE_OPENCODE_BIN", &auto_opencode)
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .env(
            "AGENTUSAGE_CURL_BIN",
            write_script(&f, "curl", &opencode_script((today, yesterday))),
        )
        .env("TMPDIR", &f.0)
        .args([
            "daily",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(!stdout.contains("SENTINEL"));
    assert_eq!(json["rows"][0]["metrics"]["total"], 317);
    let remote = json["remote"]["sources"].as_array().unwrap();
    assert_eq!(remote[0]["agent"], "codex");
    assert_eq!(remote[0]["provenance"], "local");
    assert_eq!(remote[0]["fallback"], true);
    assert!(
        remote[0]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "auth_failed")
    );
    assert_eq!(remote[1]["agent"], "opencode");
    assert_eq!(remote[1]["provenance"], "remote");
    assert_eq!(remote[1]["fallback"], false);
}

#[test]
fn independent_remote_providers_are_fetched_concurrently() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let codex_start = f.0.join("codex-start");
    let codex_end = f.0.join("codex-end");
    let codex_seen = f.0.join("codex-seen");
    let opencode_start = f.0.join("opencode-start");
    let opencode_end = f.0.join("opencode-end");
    let opencode_seen = f.0.join("opencode-seen");
    let codex = write_script(
        &f,
        "slow-codex",
        &format!(
            "#!/bin/sh\nif [ ! -f '{seen}' ]; then touch '{seen}'; date +%s%N > '{start}'; sleep 0.4; date +%s%N > '{end}'; fi\nexit 1\n",
            seen = codex_seen.display(),
            start = codex_start.display(),
            end = codex_end.display()
        ),
    );
    let opencode = write_script(
        &f,
        "slow-opencode",
        &format!(
            "#!/bin/sh\nif [ ! -f '{seen}' ]; then touch '{seen}'; date +%s%N > '{start}'; sleep 0.4; date +%s%N > '{end}'; fi\nexit 1\n",
            seen = opencode_seen.display(),
            start = opencode_start.display(),
            end = opencode_end.display()
        ),
    );
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("AGENTUSAGE_OPENCODE_BIN", &opencode)
        .args([
            "daily",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let _ = run(&mut command, 1);
    let read =
        |path: &PathBuf| -> u128 { fs::read_to_string(path).unwrap().trim().parse().unwrap() };
    let (codex_start, codex_end) = (read(&codex_start), read(&codex_end));
    let (opencode_start, opencode_end) = (read(&opencode_start), read(&opencode_end));
    assert!(codex_start < opencode_end && opencode_start < codex_end);
}

fn native_script(today: chrono::NaiveDate, signed_out: bool) -> String {
    let quota = if signed_out {
        r#"{"location":{},"data":null}"#.to_owned()
    } else {
        let rolling = today
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
            + 3_600_000;
        let weekly = rolling + 2 * 86_400_000;
        let monthly = rolling + 30 * 86_400_000;
        json!({
            "location": {},
            "data": {"go": {
                "rolling": {"percent": 10, "limited": false, "resetsAt": rolling},
                "weekly": {"percent": 84, "limited": true, "resetsAt": weekly},
                "monthly": {"percent": 47, "limited": false, "resetsAt": monthly}
            }}
        })
        .to_string()
    };
    format!(
        r#"#!/bin/sh
[ "$*" = "api --standalone --log-level none get /api/experimental/usage/limits" ] || exit 91
[ -z "$OPENAI_API_KEY$ANTHROPIC_API_KEY$AWS_SECRET_ACCESS_KEY$HTTPS_PROXY$SSLKEYLOGFILE$OPENCODE_GO_API_KEY$OPENCODE_USAGE_KEY" ] || exit 92
[ "$OPENCODE_CONFIG_PROJECT_DISABLE" = 1 ] || exit 93
case "$OPENCODE_CONFIG_CONTENT" in *'"automations":false'*) ;; *) exit 94 ;; esac
printf '%s' '{quota}'
"#
    )
}

#[test]
fn native_quota_and_verified_history_preserve_models_and_clean_temp_files() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let script = write_script(&f, "automatic-opencode", &native_script(today, false));
    let curl = write_script(&f, "curl", &opencode_script((today, yesterday)));
    fs::File::create(f.0.join("opencode.db"))
        .unwrap()
        .set_len(2 << 30)
        .unwrap();
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_OPENCODE_BIN", &script)
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .env("TMPDIR", &f.0)
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(!stdout.contains("SENTINEL"));
    let rows = json["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["metrics"]["total"], 15);
    assert_eq!(rows[1]["metrics"]["total"], 197);
    assert_eq!(rows[1]["metrics"]["input"], 175);
    assert_eq!(rows[1]["metrics"]["output"], 22);
    assert_eq!(rows[1]["metrics"]["cached_input"], 50);
    assert_eq!(rows[1]["metrics"]["cache_write"], 15);
    assert_eq!(rows[1]["metrics"]["reasoning"], Value::Null);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["quota_integration"], "opencode-cli");
    assert_eq!(remote["provenance"], "remote");
    assert_eq!(remote["scope"], "workspace");
    assert_eq!(remote["fallback"], false);
    assert_eq!(remote["quota_coverage"], "complete");
    assert_eq!(remote["quota"].as_array().unwrap().len(), 3);
    assert_eq!(remote["quota"][0]["label"], "Rolling");
    assert_eq!(remote["quota"][0]["remaining_percent"], 90.0);
    assert_eq!(remote["quota"][0]["status"], "ok");
    assert_eq!(remote["quota"][1]["label"], "Weekly");
    assert_eq!(remote["quota"][1]["status"], "rate-limited");
    assert_eq!(remote["quota"][2]["label"], "Monthly");
    assert_eq!(remote["costs"].as_array().unwrap().len(), 2);
    assert!(fs::read_dir(&f.0).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("agentusage-opencode-")
    }));

    let mut models_command = remote_command(&f);
    models_command
        .env("AGENTUSAGE_OPENCODE_BIN", &script)
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .env("TMPDIR", &f.0)
        .args([
            "models",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (models_json, _) = run(&mut models_command, 0);
    let model_rows = models_json["rows"].as_array().unwrap();
    assert_eq!(model_rows.len(), 2);
    assert_eq!(
        model_rows[0]["key"],
        json!({"provider":"opencode-go","model":"model-a"})
    );
    assert_eq!(model_rows[0]["metrics"]["total"], 197);
    assert_eq!(
        model_rows[1]["key"],
        json!({"provider":"opencode-go","model":"model-b"})
    );
    assert_eq!(model_rows[1]["metrics"]["total"], 15);
}

#[test]
fn opencode_automatic_failure_falls_back_locally_without_leaks_or_leftovers() {
    let f = Fixture::new();
    let db = database(&f);
    let today = Utc::now().date_naive();
    let today_ms = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let script = write_script(&f, "failing-opencode", &native_script(today, true));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_OPENCODE_BIN", &script)
        .env("TMPDIR", &f.0)
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, stdout) = run(&mut command, 0);
    assert!(!stdout.contains("SENTINEL"));
    assert_eq!(json["rows"][0]["metrics"]["total"], 23);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], true);
    assert_eq!(remote["provenance"], "local");
    let reasons = remote["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|value| value == "missing_credentials"));
    assert!(reasons.iter().any(|value| value == "usage_key_missing"));
    assert!(fs::read_dir(&f.0).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("agentusage-opencode-")
    }));
}

#[test]
fn opencode_redirect_status_falls_back_and_curl_never_follows_redirects() {
    let f = Fixture::new();
    let db = database(&f);
    let today = Utc::now().date_naive();
    let today_ms = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let curl = write_script(
        &f,
        "redirect-curl",
        r#"#!/bin/sh
config=$(cat)
printf '%s' "$config" | grep -Fq 'max-redirs = 0' || exit 90
printf '%s' "$config" | grep -Fq 'proto-redir = "=https"' || exit 90
case "$config" in
  *go/v1/usage*)
    printf '%s' '{"usage":{"rolling":{"status":"ok","percent":1,"resetsAt":"2030-01-01T00:00:00.000Z"},"weekly":{"status":"ok","percent":1,"resetsAt":"2030-01-02T00:00:00.000Z"},"monthly":{"status":"ok","percent":1,"resetsAt":"2030-02-01T00:00:00.000Z"}}}'
    printf '__AGENTUSAGE_HTTP_STATUS__200'
    ;;
  *console/api/v2/me*) printf '%s' '{"permissions":"restricted","scopes":["usage:read"],"effective_role":"owner","credential":{"kind":"personal_key","expires_at":null,"user":{"email":"SENTINEL"}}}__AGENTUSAGE_HTTP_STATUS__200' ;;
  *usage/export*)
    printf 'SENTINEL_REDIRECT_BODY'
    printf '__AGENTUSAGE_HTTP_STATUS__302'
    ;;
  *) printf '__AGENTUSAGE_HTTP_STATUS__404' ;;
esac
"#,
    );
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, _) = run(&mut command, 0);
    assert_eq!(json["rows"][0]["metrics"]["total"], 23);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], true);
    assert_eq!(remote["quota_coverage"], "complete");
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "remote_unavailable")
    );
}

#[test]
fn concurrent_opencode_automatic_runs_are_isolated() {
    let first_fixture = Fixture::new();
    let second_fixture = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let first_script = write_script(
        &first_fixture,
        "automatic-opencode",
        &native_script(today, false),
    );
    let second_script = write_script(
        &second_fixture,
        "automatic-opencode",
        &native_script(today, false),
    );
    let build = |fixture: &Fixture, script: PathBuf| {
        let mut command = remote_command(fixture);
        command
            .env("AGENTUSAGE_OPENCODE_BIN", script)
            .env("TMPDIR", &fixture.0)
            .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
            .env(
                "AGENTUSAGE_CURL_BIN",
                write_script(fixture, "curl", &opencode_script((today, yesterday))),
            )
            .args([
                "daily",
                "--remote",
                "--agent",
                "opencode",
                "--timezone",
                "utc",
                "--from",
                &yesterday.to_string(),
                "--to",
                &today.to_string(),
                "--json",
            ]);
        command
    };
    let mut first = build(&first_fixture, first_script);
    let mut second = build(&second_fixture, second_script);
    let (first_result, second_result) = std::thread::scope(|scope| {
        let first_handle = scope.spawn(|| run(&mut first, 0));
        let second_handle = scope.spawn(|| run(&mut second, 0));
        (first_handle.join().unwrap(), second_handle.join().unwrap())
    });
    assert_eq!(first_result.0["rows"][1]["metrics"]["total"], 197);
    assert_eq!(second_result.0["rows"][1]["metrics"]["total"], 197);
    for fixture in [&first_fixture, &second_fixture] {
        assert!(fs::read_dir(&fixture.0).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("agentusage-opencode-")
        }));
    }
}

#[test]
fn curl_failure_rejects_complete_looking_csv_and_disables_user_config() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let yesterday = today.pred_opt().unwrap();
    let trace = f.0.join("trace");
    fs::write(
        f.0.join(".curlrc"),
        format!("trace-ascii = \"{}\"", trace.display()),
    )
    .unwrap();
    for code in [28, 18, 56, 0] {
        let script=opencode_script((today,yesterday)).replace("config=$(cat)",r#"
[ "$1" = -q ] && [ "$2" = --config ] && [ "$3" = - ] || exit 99
[ -z "$CURL_HOME$HOME$CURL_CA_BUNDLE$SSLKEYLOGFILE$OPENAI_API_KEY$AWS_SECRET_ACCESS_KEY$OPENCODE_USAGE_KEY$HTTPS_PROXY" ] || exit 99
config=$(cat)"#);
        let script = script.replace(
            "  *usage/export*)",
            &format!("  *usage/export*)\ntrap 'exit {code}' EXIT"),
        );
        let curl = write_script(&f, "curl", &script);
        let mut command = remote_command(&f);
        command
            .env("CURL_HOME", &f.0)
            .env("HOME", &f.0)
            .env("SSLKEYLOGFILE", &trace)
            .env("CURL_CA_BUNDLE", "SENTINEL")
            .env("OPENAI_API_KEY", "SENTINEL")
            .env("AWS_SECRET_ACCESS_KEY", "SENTINEL")
            .env("HTTPS_PROXY", "SENTINEL")
            .env("OPENCODE_USAGE_KEY", "SENTINEL")
            .env("AGENTUSAGE_CURL_BIN", curl)
            .args(["agents", "--agent", "opencode", "--json"]);
        let (json, _) = run(&mut command, if code == 0 { 0 } else { 1 });
        let source = &json["remote"]["sources"][0];
        assert_eq!(source["fallback"], code != 0);
        if code != 0 {
            let reason = if code == 28 {
                "remote_timeout"
            } else {
                "remote_unavailable"
            };
            assert!(
                source["reasons"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == reason)
            );
            assert_eq!(source["costs"], json!([]));
        }
        assert!(!trace.exists());
    }
}

#[test]
fn cold_start_transient_timeout_retries_once_and_succeeds() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let today_ms = today
        .and_hms_opt(12, 0, 0)
        .unwrap()
        .and_utc()
        .timestamp_millis();
    let db = database(&f);
    db.execute_batch(&format!(
        "UPDATE session_message SET data=json_set(data,'$.time.completed',{today_ms});"
    ))
    .unwrap();
    let marker = f.0.join("cold-timeout");
    let script = opencode_script((today, yesterday)).replace(
        "  *usage/export*)\n",
        &format!(
            "  *usage/export*)\nif [ ! -f '{0}' ]; then touch '{0}'; printf '__AGENTUSAGE_HTTP_STATUS__000'; exit 28; fi\n",
            marker.display()
        ),
    );
    let curl = write_script(&f, "fake-curl", &script);
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CURL_BIN", &curl)
        .env("OPENCODE_GO_API_KEY", "quota-SENTINEL")
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .args([
            "daily",
            "--remote",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, _) = run(&mut command, 0);
    assert!(marker.exists());
    assert_eq!(json["remote"]["sources"][0]["fallback"], false);
    assert_eq!(json["remote"]["sources"][0]["provenance"], "remote");
    assert_eq!(json["rows"][1]["metrics"]["total"], 197);
}

#[test]
fn remote_calendar_preserves_days_and_filters_costs_in_non_utc_zone() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let yesterday = today.pred_opt().unwrap();
    let curl = write_script(&f, "curl", &opencode_script((today, yesterday)));
    for args in [
        vec!["--from", &today.to_string()],
        vec!["--model", "model-a"],
        vec!["--to", &yesterday.to_string()],
    ] {
        let mut command = remote_command(&f);
        command
            .env("TZ", "Etc/GMT+2")
            .env("AGENTUSAGE_CURL_BIN", &curl)
            .env("OPENCODE_USAGE_KEY", "SENTINEL")
            .args(["daily", "--agent", "opencode", "--json"])
            .args(&args);
        let exit = if args[0] == "--from" { 0 } else { 1 };
        let (json, _) = run(&mut command, exit);
        assert_eq!(json["timezone"], "utc");
        let source = &json["remote"]["sources"][0];
        assert_eq!(source["bucket_timezone"], "utc");
        assert_eq!(source["costs"].as_array().unwrap().len(), 1);
        let expected = if args[0] == "--to" { yesterday } else { today };
        let row = json["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["key"]["from"] == expected.to_string())
            .unwrap();
        assert_eq!(row["key"]["from"], expected.to_string());
        assert_eq!(source["costs"][0]["day"], expected.to_string());
    }
    let result = remote_command(&f)
        .args(["--timezone", "local"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
}

fn interactive_setup(command: &mut Command, expected: i32) {
    let _ = interactive_setup_with(command, expected, None);
}

fn interactive_setup_with(command: &mut Command, expected: i32, consent: Option<&str>) -> String {
    use std::{
        io::{Read, Write},
        os::fd::FromRawFd,
        process::Stdio,
    };
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: openpty initializes both owned descriptors on success.
    let (mut terminal, input) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null()
            ),
            0
        );
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    let child = command
        .args(["setup", "opencode"])
        .stdin(input.try_clone().unwrap())
        .stderr(input)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut prompt = Vec::new();
    let mut poll = libc::pollfd {
        fd: master,
        events: libc::POLLIN,
        revents: 0,
    };
    while !prompt.ends_with(b"(hidden): ") {
        // SAFETY: the terminal owns master for the duration of the poll.
        assert_eq!(unsafe { libc::poll(&mut poll, 1, 3000) }, 1);
        let mut bytes = [0; 512];
        let n = terminal.read(&mut bytes).unwrap();
        assert!(n > 0);
        prompt.extend_from_slice(&bytes[..n]);
    }
    assert!(
        String::from_utf8(prompt.clone())
            .unwrap()
            .contains("Usage: Read")
    );
    terminal.write_all(b"usage-SENTINEL\n").unwrap();
    if let Some(answer) = consent {
        while !prompt.ends_with(b"[y/N]: ") {
            // SAFETY: the terminal owns master for the duration of the poll.
            assert_eq!(unsafe { libc::poll(&mut poll, 1, 3000) }, 1);
            let mut bytes = [0; 512];
            let n = terminal.read(&mut bytes).unwrap();
            assert!(n > 0);
            prompt.extend_from_slice(&bytes[..n]);
        }
        let text = String::from_utf8_lossy(&prompt);
        assert!(text.contains("not encrypted at rest"));
        assert!(text.contains("credentials.json"));
        terminal
            .write_all(format!("{answer}\n").as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(expected));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("SENTINEL"));
    loop {
        let mut poll = libc::pollfd {
            fd: master,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: the terminal owns master for the duration of the poll.
        let ready = unsafe { libc::poll(&mut poll, 1, 100) };
        if ready <= 0 {
            break;
        }
        let mut remaining = [0; 1024];
        match terminal.read(&mut remaining) {
            Ok(0) | Err(_) => break,
            Ok(length) => prompt.extend_from_slice(&remaining[..length]),
        }
    }
    let text = String::from_utf8_lossy(&prompt);
    assert!(!text.contains("SENTINEL"));
    format!("{stdout}{text}")
}

#[test]
fn setup_verifies_before_store_and_changed_permissions_block_only_history() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let curl = write_script(
        &f,
        "curl",
        &opencode_script((today, today.pred_opt().unwrap())),
    );
    let native = write_script(&f, "native", &native_script(today, false));
    let entry = f.0.join("stored");
    let store = write_script(
        &f,
        "secret-tool",
        &format!(
            r#"#!/bin/sh
[ "$SECRET_BACKEND" = service ] || exit 99
[ -z "$OPENCODE_USAGE_KEY" ] || exit 99
case "$*" in
  'store --label=AgentUsage OpenCode usage application agentusage purpose opencode-usage')
    [ "$(cat)" = usage-SENTINEL ] || exit 98
    touch '{0}' ;;
  'search application agentusage purpose opencode-usage')
    if test -f '{0}'; then printf 'secret = usage-SENTINEL\n'; fi ;;
  'clear application agentusage purpose opencode-usage') rm '{0}' ;;
  *) exit 99 ;;
esac
"#,
            entry.display()
        ),
    );
    let command = || {
        let mut command = remote_command(&f);
        command
            .env("PATH", format!("{}:/usr/bin:/bin", f.0.display()))
            .env("AGENTUSAGE_CURL_BIN", &curl)
            .env("AGENTUSAGE_OPENCODE_BIN", &native);
        command
    };
    let bad = write_script(
        &f,
        "bad",
        &opencode_script((today, today.pred_opt().unwrap())).replace("restricted", "all"),
    );
    interactive_setup(command().env("AGENTUSAGE_CURL_BIN", &bad), 1);
    assert!(!entry.exists());
    interactive_setup(&mut command(), 0);
    assert!(entry.exists());
    let config = command().arg("config").output().unwrap();
    let output = String::from_utf8(config.stdout).unwrap();
    assert!(output.contains("Secret Service") && !output.contains("SENTINEL"));
    let today_string = today.to_string();
    let args = [
        "daily",
        "--agent",
        "opencode",
        "--from",
        &today_string,
        "--to",
        &today_string,
        "--json",
    ];
    let (good, _) = run(command().args(args), 0);
    assert_eq!(good["remote"]["sources"][0]["fallback"], false);
    let (changed, _) = run(command().env("AGENTUSAGE_CURL_BIN", bad).args(args), 1);
    let source = &changed["remote"]["sources"][0];
    assert_eq!(source["fallback"], true);
    assert_eq!(source["quota_coverage"], "complete");
    assert!(
        command()
            .args(["disconnect", "opencode"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(!entry.exists());
    fs::write(store, "#!/bin/sh\nexit 1\n").unwrap();
    interactive_setup_with(&mut command(), 1, Some("n"));
    assert!(!entry.exists());
    assert!(!f.0.join(".config/agentusage/credentials.json").exists());
    let (headless, _) = run(
        command()
            .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
            .args(args),
        0,
    );
    assert_eq!(headless["remote"]["sources"][0]["fallback"], false);
}

#[test]
fn strict_local_skips_store_subprocesses_and_hint_even_with_config_commands() {
    let f = Fixture::new();
    let marker = f.0.join("called");
    let helper = write_script(
        &f,
        "secret-tool",
        &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    );
    for args in [
        vec!["--agent", "opencode"],
        vec!["setup", "opencode"],
        vec!["config"],
        vec!["disconnect", "opencode"],
    ] {
        let output = remote_command(&f)
            .env("PATH", format!("{}:/usr/bin:/bin", f.0.display()))
            .env("AGENTUSAGE_OPENCODE_BIN", &helper)
            .env("AGENTUSAGE_CURL_BIN", &helper)
            .arg("--local")
            .args(&args)
            .output()
            .unwrap();
        assert!(!marker.exists());
        assert!(
            !String::from_utf8(output.stdout)
                .unwrap()
                .contains("setup opencode")
        );
        if args[0] != "--agent" {
            assert_eq!(output.status.code(), Some(2));
        }
    }
}

fn file_storage_command(fixture: &Fixture, curl: &PathBuf) -> Command {
    let mut command = remote_command(fixture);
    command
        .env("PATH", format!("{}:/usr/bin:/bin", fixture.0.display()))
        .env("AGENTUSAGE_CURL_BIN", curl);
    command
}

#[test]
fn file_storage_requires_consent_persists_across_processes_and_disconnects() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let curl = write_script(&f, "curl", &opencode_script((today, yesterday)));
    write_script(&f, "secret-tool", "#!/bin/sh\nexit 1\n");
    let dir = f.0.join(".config/agentusage");
    let path = dir.join("credentials.json");
    let args = [
        "daily",
        "--agent",
        "opencode",
        "--timezone",
        "utc",
        "--from",
        &yesterday.to_string(),
        "--to",
        &today.to_string(),
        "--json",
    ];

    let declined = interactive_setup_with(&mut file_storage_command(&f, &curl), 1, Some("n"));
    assert!(declined.contains("file storage was declined"));
    assert!(!path.exists());
    assert!(!dir.exists());

    let accepted = interactive_setup_with(&mut file_storage_command(&f, &curl), 0, Some("y"));
    assert!(accepted.contains("saved") || accepted.contains("Saved"));
    assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    let metadata = path.metadata().unwrap();
    assert_eq!(metadata.mode() & 0o777, 0o600);
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    let stored: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(stored["api_key"], "usage-SENTINEL");

    let config = file_storage_command(&f, &curl)
        .arg("config")
        .output()
        .unwrap();
    assert!(config.status.success());
    let config_text = String::from_utf8(config.stdout).unwrap();
    assert!(config_text.contains("credentials.json"));
    assert!(config_text.contains("not encrypted at rest"));
    assert!(!config_text.contains("SENTINEL"));

    let (json, stdout) = run(file_storage_command(&f, &curl).args(args), 0);
    assert!(!stdout.contains("SENTINEL"));
    assert_eq!(json["rows"][0]["metrics"]["total"], 15);
    assert_eq!(json["rows"][1]["metrics"]["total"], 197);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["fallback"], false);
    assert_eq!(remote["provenance"], "remote");

    let bad_curl = write_script(
        &f,
        "bad-curl",
        &opencode_script((today, yesterday)).replace("restricted", "all"),
    );
    let mut bad = file_storage_command(&f, &bad_curl);
    bad.args(args);
    let (bad_json, _) = run(&mut bad, 1);
    let bad_remote = &bad_json["remote"]["sources"][0];
    assert_eq!(bad_remote["fallback"], true);
    assert!(
        bad_remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "invalid_credentials")
    );
    assert!(
        !bad_remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "credential_storage_error")
    );

    let removed = file_storage_command(&f, &curl)
        .args(["disconnect", "opencode"])
        .output()
        .unwrap();
    assert!(removed.status.success());
    let removed_text = String::from_utf8(removed.stdout).unwrap();
    assert!(removed_text.contains("credentials file entry"));
    assert!(!removed_text.contains("SENTINEL"));
    assert!(!path.exists());

    let after = file_storage_command(&f, &curl)
        .arg("config")
        .output()
        .unwrap();
    assert!(after.status.success());
    assert!(String::from_utf8(after.stdout).unwrap().contains("no key"));
}

#[test]
fn file_storage_rejects_unsafe_paths_and_reports_storage_failure_distinctly() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let curl = write_script(&f, "curl", &opencode_script((today, yesterday)));
    let bad_verify = write_script(
        &f,
        "bad-verify",
        &opencode_script((today, yesterday)).replace("restricted", "all"),
    );
    write_script(&f, "secret-tool", "#!/bin/sh\nexit 1\n");
    let dir = f.0.join(".config").join("agentusage");
    let path = dir.join("credentials.json");

    let invalid = interactive_setup_with(&mut file_storage_command(&f, &bad_verify), 1, None);
    assert!(invalid.contains("Could not verify an active key"));
    assert!(!invalid.contains("Could not save"));
    assert!(!path.exists());

    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let target = f.0.join("credential-target.json");
    symlink(&target, &path).unwrap();
    let symlink_file = interactive_setup_with(&mut file_storage_command(&f, &curl), 1, Some("y"));
    assert!(symlink_file.contains("Could not save the key"));
    assert!(symlink_file.contains("No key was saved"));
    assert!(!symlink_file.contains("Could not verify"));
    assert!(!target.exists());
    fs::remove_file(&path).unwrap();

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let bad_dir = interactive_setup_with(&mut file_storage_command(&f, &curl), 1, Some("y"));
    assert!(bad_dir.contains("Could not save the key"));
    assert!(!path.exists());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();

    fs::write(&path, r#"{"api_key":"usage-OTHER"}"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let marker = f.0.join("curl-called");
    let marker_curl = write_script(
        &f,
        "marker-curl",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    let mut command = file_storage_command(&f, &marker_curl);
    command.args([
        "daily",
        "--agent",
        "opencode",
        "--timezone",
        "utc",
        "--from",
        &yesterday.to_string(),
        "--to",
        &today.to_string(),
        "--json",
    ]);
    let (json, _) = run(&mut command, 1);
    let remote = &json["remote"]["sources"][0];
    let reasons = remote["reasons"].as_array().unwrap();
    assert!(
        reasons
            .iter()
            .any(|value| value == "credential_storage_error")
    );
    assert!(!reasons.iter().any(|value| value == "invalid_credentials"));
    assert!(!marker.exists());
    assert!(!json.to_string().contains("usage-OTHER"));
}

#[test]
fn file_storage_rejects_symlinked_directory_and_strict_local_skips_it() {
    let f = Fixture::new();
    let (today, _) = today_timestamp();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let curl = write_script(&f, "curl", &opencode_script((today, yesterday)));
    write_script(&f, "secret-tool", "#!/bin/sh\nexit 1\n");
    let config_dir = f.0.join(".config");
    fs::create_dir(&config_dir).unwrap();
    let target = f.0.join("outside-agentusage");
    fs::create_dir(&target).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
    let dir = config_dir.join("agentusage");
    symlink(&target, &dir).unwrap();
    let linked = interactive_setup_with(&mut file_storage_command(&f, &curl), 1, Some("y"));
    assert!(linked.contains("Could not save the key"));
    assert!(!target.join("credentials.json").exists());

    let marker = f.0.join("called");
    let helper = write_script(
        &f,
        "local-helper",
        &format!("#!/bin/sh\ntouch '{}'\nexit 99\n", marker.display()),
    );
    let mut local = remote_command(&f);
    local
        .env("PATH", format!("{}:/usr/bin:/bin", f.0.display()))
        .env("AGENTUSAGE_OPENCODE_BIN", &helper)
        .env("AGENTUSAGE_CURL_BIN", &helper)
        .arg("--local")
        .args([
            "daily",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &yesterday.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let output = local.output().unwrap();
    assert!(!marker.exists());
    assert!(
        !String::from_utf8(output.stdout)
            .unwrap()
            .contains("credential_storage_error")
    );
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("SENTINEL")
    );
    assert!(!linked.contains("SENTINEL"));
}

#[test]
fn calendar_boundary_warning_is_in_dashboard_footer() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let codex = write_script(&f, "codex-warning", &codex_script(today, 777));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("TMPDIR", &f.0)
        .env("COLUMNS", "80")
        .args([
            "overview",
            "--timezone",
            "utc",
            "--to",
            &today.to_string(),
            "--no-color",
        ]);
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    let note = "Totals match date labels. Codex day boundaries may differ from UTC.";
    assert!(text.contains(note), "{text}");
    let note_pos = text.find(note).unwrap();
    let headline_pos = text.find("tokens").unwrap();
    assert!(note_pos > headline_pos);
    let coverage_pos = text.rfind("Partial coverage").unwrap();
    assert!(note_pos > coverage_pos);
    assert!(text.trim_end().ends_with(note));
}

#[test]
fn dashboard_today_usage_is_partial_or_unavailable_without_inventing_values() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let yesterday = today.checked_sub_days(Days::new(1)).unwrap();
    let args = [
        "overview",
        "--agent",
        "codex",
        "--agent",
        "opencode",
        "--timezone",
        "utc",
        "--to",
        &today.to_string(),
        "--json",
    ];

    let codex = write_script(&f, "codex-today", &codex_script(today, 777));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("TMPDIR", &f.0)
        .args(args);
    let (json, _) = run(&mut command, 1);
    assert_eq!(json["today"], json!({"total": 777, "coverage": "partial"}));

    let mut text_command = remote_command(&f);
    text_command
        .env("AGENTUSAGE_CODEX_BIN", &codex)
        .env("TMPDIR", &f.0)
        .env("COLUMNS", "80")
        .args([
            "overview",
            "--agent",
            "codex",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--to",
            &today.to_string(),
            "--no-color",
        ]);
    let text_output = text_command.output().unwrap();
    let text = String::from_utf8(text_output.stdout).unwrap();
    let today_line = text
        .lines()
        .find(|line| line.contains("Today so far"))
        .unwrap();
    assert!(today_line.contains("777 ~"), "{text}");

    let opencode = write_script(&f, "opencode-today", &opencode_script((today, yesterday)));
    let failing_codex = write_script(&f, "fail-codex-today", "#!/bin/sh\nexit 1\n");
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &failing_codex)
        .env("OPENCODE_USAGE_KEY", "usage-SENTINEL")
        .env("AGENTUSAGE_CURL_BIN", &opencode)
        .env("TMPDIR", &f.0)
        .args(args);
    let (json, _) = run(&mut command, 1);
    assert_eq!(json["today"], json!({"total": 197, "coverage": "partial"}));

    let codex_yesterday = write_script(&f, "codex-yesterday", &codex_script(yesterday, 777));
    let mut command = remote_command(&f);
    command
        .env("AGENTUSAGE_CODEX_BIN", &codex_yesterday)
        .env("TMPDIR", &f.0)
        .args(args);
    let (json, _) = run(&mut command, 1);
    assert_eq!(
        json["today"],
        json!({"total": null, "coverage": "unavailable"})
    );
}

#[test]
fn quota_stays_independent_when_file_credentials_fail() {
    let f = Fixture::new();
    let today = Utc::now().date_naive();
    let native = write_script(&f, "native", &native_script(today, false));
    write_script(&f, "secret-tool", "#!/bin/sh\nexit 1\n");
    let dir = f.0.join(".config/agentusage");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("credentials.json");
    fs::write(&path, r#"{"api_key":"usage-OTHER"}"#).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let marker = f.0.join("curl-called");
    let curl = write_script(
        &f,
        "marker-curl",
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    let mut command = file_storage_command(&f, &curl);
    command
        .env("AGENTUSAGE_OPENCODE_BIN", &native)
        .env("TMPDIR", &f.0)
        .args([
            "daily",
            "--agent",
            "opencode",
            "--timezone",
            "utc",
            "--from",
            &today.to_string(),
            "--to",
            &today.to_string(),
            "--json",
        ]);
    let (json, _) = run(&mut command, 1);
    let remote = &json["remote"]["sources"][0];
    assert_eq!(remote["quota_integration"], "opencode-cli");
    assert_eq!(remote["quota"].as_array().unwrap().len(), 3);
    assert_eq!(remote["quota_coverage"], "complete");
    assert!(
        remote["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "credential_storage_error")
    );
    assert!(!marker.exists());
}
