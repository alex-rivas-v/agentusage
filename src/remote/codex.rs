use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    io::{BufReader, Read, Take, Write},
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use chrono::{DateTime, NaiveDate};
use serde_json::Value;

use super::{
    CODEX_INTEGRATION, CODEX_PROVIDER, FetchOutcome, QuotaMeter, Request, new_source, process,
    remote_status,
};
use crate::{
    report::Group,
    usage::{Agent, Coverage, Increment, Metrics},
};

const MAX_LINE: usize = 1024 * 1024;
const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(10);

struct RpcOutcome {
    rate_limits: Result<Value, &'static str>,
    usage: Result<Value, &'static str>,
}

pub(super) fn fetch(request: &Request<'_>) -> FetchOutcome {
    let unsupported =
        matches!(request.group, Group::Sessions | Group::Models) || !request.models.is_empty();
    let executable = env::var_os("AGENTUSAGE_CODEX_BIN")
        .or_else(|| env::var_os("CODEX_BIN"))
        .unwrap_or_else(|| OsString::from("codex"));
    let rpc = run_app_server(&executable, APP_SERVER_TIMEOUT);
    let mut source = new_source(Agent::Codex, CODEX_PROVIDER, CODEX_INTEGRATION);
    source.freshness = Some(request.now);

    let rate_limits = rpc.rate_limits.and_then(parse_rate_limits);
    let mut quota_reasons = BTreeSet::new();
    match rate_limits {
        Ok((meters, plan)) => {
            source.plan = plan;
            source.quota = meters;
            source.quota_coverage = quota_coverage(&source.quota, &mut quota_reasons);
        }
        Err(reason) => {
            source.quota_coverage = Coverage::Unavailable;
            quota_reasons.insert(reason);
        }
    }
    source.reasons.extend(quota_reasons.iter().copied());

    if unsupported {
        source.reasons.insert("remote_unsupported_dimension");
        return FetchOutcome {
            source,
            status: None,
            records: Vec::new(),
        };
    }

    let profile = match rpc.usage.and_then(parse_profile) {
        Ok(profile) => profile,
        Err(reason) => {
            source.reasons.insert(reason);
            source.remote_coverage = Coverage::Unavailable;
            return FetchOutcome {
                source,
                status: None,
                records: Vec::new(),
            };
        }
    };
    source.lifetime_tokens = profile.lifetime_tokens;
    let Some(buckets) = profile.buckets else {
        source.reasons.insert("remote_unavailable");
        source.remote_coverage = Coverage::Unavailable;
        return FetchOutcome {
            source,
            status: None,
            records: Vec::new(),
        };
    };
    if buckets.is_empty() {
        source.reasons.insert("remote_unavailable");
        source.remote_coverage = Coverage::Unavailable;
        return FetchOutcome {
            source,
            status: None,
            records: Vec::new(),
        };
    }
    let usage_reasons = BTreeSet::new();
    let mut records = Vec::with_capacity(buckets.len());
    for (day, tokens) in buckets {
        let occurred_at = day.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
        records.push(Increment {
            agent: Agent::Codex,
            session_key: "remote".into(),
            event_key: format!("remote:{day}"),
            occurred_at,
            day: Some(day),
            provider: None,
            model: None,
            // The app-server daily history reports account token activity as one total.
            // Components are not available and must not be inferred or combined.
            metrics: Metrics {
                input: None,
                output: None,
                cached_input: None,
                cache_write: None,
                reasoning: None,
                reported_total: Some(tokens),
                total: Some(tokens),
            },
        });
    }
    source.remote_coverage = if usage_reasons.is_empty() {
        Coverage::Complete
    } else {
        Coverage::Partial
    };
    source.bucket_timezone = "undocumented";
    source.provenance = "remote";
    source.scope = "account";
    source.fallback = false;
    source.coverage = source.remote_coverage;
    source.reasons.extend(usage_reasons.iter().copied());
    let status = remote_status(Agent::Codex, true, usage_reasons);
    FetchOutcome {
        source,
        status: Some(status),
        records,
    }
}

fn quota_coverage(meters: &[QuotaMeter], reasons: &mut BTreeSet<&'static str>) -> Coverage {
    if meters.is_empty() {
        return Coverage::Unavailable;
    }
    let partial = meters.iter().any(|meter| {
        meter.used_percent.is_none()
            || meter.remaining_percent.is_none()
            || meter.resets_at.is_none()
    });
    if partial {
        reasons.insert("remote_partial");
        Coverage::Partial
    } else {
        Coverage::Complete
    }
}

fn parse_rate_limits(result: Value) -> Result<(Vec<QuotaMeter>, Option<String>), &'static str> {
    let object = result.as_object().ok_or("remote_malformed")?;
    let mut snapshots: BTreeMap<String, &Value> = BTreeMap::new();
    if let Some(by_id) = object.get("rateLimitsByLimitId").and_then(Value::as_object) {
        for (key, snapshot) in by_id {
            snapshots.insert(key.clone(), snapshot);
        }
    }
    if snapshots.is_empty()
        && let Some(snapshot) = object.get("rateLimits").filter(|v| v.is_object())
    {
        let id = snapshot
            .get("limitId")
            .and_then(Value::as_str)
            .filter(|s| valid_label(s))
            .unwrap_or("codex")
            .to_owned();
        snapshots.insert(id, snapshot);
    }
    let mut meters = Vec::new();
    let mut plan = None;
    for (key, snapshot) in snapshots {
        let snapshot = snapshot.as_object().ok_or("remote_malformed")?;
        let limit_id = snapshot
            .get("limitId")
            .and_then(Value::as_str)
            .filter(|s| valid_label(s))
            .or_else(|| valid_label(&key).then_some(key.as_str()))
            .unwrap_or("codex")
            .to_owned();
        if plan.is_none() {
            plan = snapshot
                .get("planType")
                .and_then(Value::as_str)
                .filter(|s| valid_label(s))
                .map(ToOwned::to_owned);
        }
        for (kind, field) in [("primary", "primary"), ("secondary", "secondary")] {
            let Some(window) = snapshot.get(field) else {
                continue;
            };
            if window.is_null() {
                continue;
            }
            let window = window.as_object().ok_or("remote_malformed")?;
            let used = window
                .get("usedPercent")
                .ok_or("remote_malformed")?
                .as_f64()
                .ok_or("remote_malformed")?;
            if !used.is_finite() || !(0.0..=100.0).contains(&used) {
                return Err("remote_malformed");
            }
            let minutes = match window.get("windowDurationMins") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .or_else(|| value.as_i64().and_then(|v| u64::try_from(v).ok()))
                        .ok_or("remote_malformed")?,
                ),
            };
            let resets_at = match window.get("resetsAt") {
                None | Some(Value::Null) => None,
                Some(value) => {
                    let seconds = value.as_i64().ok_or("remote_malformed")?;
                    Some(DateTime::from_timestamp(seconds, 0).ok_or("remote_malformed")?)
                }
            };
            meters.push(QuotaMeter {
                id: format!("{limit_id}-{kind}"),
                label: window_label(minutes, kind),
                status: None,
                used_percent: Some(used),
                remaining_percent: Some(100.0 - used),
                window_minutes: minutes,
                resets_at,
            });
        }
    }
    if meters.is_empty() {
        return Err("remote_malformed");
    }
    Ok((meters, plan))
}

fn window_label(minutes: Option<u64>, kind: &str) -> String {
    match minutes {
        Some(300) => "5-hour".into(),
        Some(10_080) => "Weekly".into(),
        Some(1_440) => "Daily".into(),
        Some(minutes) if minutes % 60 == 0 => format!("{}h", minutes / 60),
        Some(minutes) => format!("{minutes} min"),
        None => match kind {
            "primary" => "Primary".into(),
            _ => "Secondary".into(),
        },
    }
}

#[derive(Debug)]
struct Profile {
    lifetime_tokens: Option<u64>,
    buckets: Option<Vec<(NaiveDate, u64)>>,
}

fn parse_profile(result: Value) -> Result<Profile, &'static str> {
    let object = result.as_object().ok_or("remote_malformed")?;
    let summary = object
        .get("summary")
        .and_then(Value::as_object)
        .ok_or("remote_malformed")?;
    let lifetime_tokens = match summary.get("lifetimeTokens") {
        None | Some(Value::Null) => None,
        Some(value) => Some(nonnegative_u64(value)?),
    };
    let buckets = match object.get("dailyUsageBuckets") {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => {
            let mut buckets = Vec::with_capacity(values.len());
            let mut seen = BTreeSet::new();
            for item in values {
                let item = item.as_object().ok_or("remote_malformed")?;
                let start = item
                    .get("startDate")
                    .and_then(Value::as_str)
                    .ok_or("remote_malformed")?;
                if start.len() != 10 {
                    return Err("remote_malformed");
                }
                let day =
                    NaiveDate::parse_from_str(start, "%Y-%m-%d").map_err(|_| "remote_malformed")?;
                if !crate::report::supported_date(&day) || !seen.insert(day) {
                    return Err("remote_malformed");
                }
                let tokens = item
                    .get("tokens")
                    .ok_or("remote_malformed")
                    .and_then(nonnegative_u64)?;
                buckets.push((day, tokens));
            }
            buckets.sort_by_key(|(day, _)| *day);
            Some(buckets)
        }
        Some(_) => return Err("remote_malformed"),
    };
    Ok(Profile {
        lifetime_tokens,
        buckets,
    })
}

fn nonnegative_u64(value: &Value) -> Result<u64, &'static str> {
    if let Some(number) = value.as_u64() {
        return Ok(number);
    }
    Err("remote_malformed")
}

fn valid_label(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

fn run_app_server(executable: &std::ffi::OsStr, timeout: Duration) -> RpcOutcome {
    match run_app_server_inner(executable, timeout) {
        Ok(outcome) => outcome,
        Err(reason) => RpcOutcome {
            rate_limits: Err(reason),
            usage: Err(reason),
        },
    }
}

fn run_app_server_inner(
    executable: &std::ffi::OsStr,
    timeout: Duration,
) -> Result<RpcOutcome, &'static str> {
    let deadline = Instant::now() + timeout;
    let mut command = process::command(executable);
    command
        .args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped());
    for name in ["HOME", "CODEX_HOME"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut guard = process::Group::spawn(&mut command)?;
    let mut reader = Responses {
        stream: BufReader::new(guard.stdout(deadline)?.take(MAX_BYTES)),
        lines: 0,
    };
    let child = &mut guard.0;
    send_message(
        child,
        &serde_json::json!({
            "method": "initialize",
            "id": 1,
            "params": {
                "clientInfo": {
                    "name": "agentusage",
                    "title": "AgentUsage",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }
        }),
    )?;
    let init = reader.read(1)?;
    rpc_result(init)?;
    send_message(
        child,
        &serde_json::json!({"method": "initialized", "params": {}}),
    )?;
    send_message(
        child,
        &serde_json::json!({"method": "account/rateLimits/read", "id": 2}),
    )?;
    let rate_limits = rpc_result(reader.read(2)?);
    send_message(
        child,
        &serde_json::json!({"method": "account/usage/read", "id": 3}),
    )?;
    let usage = reader.read(3).and_then(rpc_result);
    Ok(RpcOutcome { rate_limits, usage })
}

fn send_message(child: &mut Child, message: &Value) -> Result<(), &'static str> {
    let stdin = child.stdin.as_mut().ok_or("remote_unavailable")?;
    serde_json::to_writer(&mut *stdin, message).map_err(|_| "remote_unavailable")?;
    stdin.write_all(b"\n").map_err(|_| "remote_unavailable")?;
    stdin.flush().map_err(|_| "remote_unavailable")
}

const MAX_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINES: usize = 256;

struct Responses {
    stream: BufReader<Take<process::Output>>,
    lines: usize,
}

impl Responses {
    fn read(&mut self, wanted_id: i64) -> Result<Value, &'static str> {
        loop {
            if self.lines >= MAX_LINES
                || (self.stream.buffer().is_empty() && self.stream.get_ref().limit() == 0)
            {
                return Err("remote_malformed");
            }
            self.lines += 1;
            let line = process::line(&mut self.stream, MAX_LINE)?;
            let value: Value = serde_json::from_slice(&line).map_err(|_| "remote_malformed")?;
            let Some(id) = value.get("id").and_then(Value::as_i64) else {
                continue;
            };
            if id == wanted_id {
                return Ok(value);
            }
        }
    }
}

fn rpc_result(message: Value) -> Result<Value, &'static str> {
    if let Some(error) = message.get("error").filter(|value| !value.is_null()) {
        let code = error.get("code").and_then(Value::as_i64);
        if code == Some(-32601) {
            return Err("remote_unsupported");
        }
        if let Some(text) = error.get("message").and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("401")
                || lower.contains("unauthorized")
                || lower.contains("authentication")
                || lower.contains("sign in")
            {
                return Err("auth_failed");
            }
            if lower.contains("timeout") || lower.contains("timed out") {
                return Err("remote_timeout");
            }
            if lower.contains("not found")
                || lower.contains("unavailable")
                || lower.contains("unsupported")
                || lower.contains("not initialized")
            {
                return Err("remote_unsupported");
            }
        }
        return Err("remote_unavailable");
    }
    message.get("result").cloned().ok_or("remote_malformed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Script(PathBuf);

    impl Script {
        fn new(body: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agentusage-remote-codex-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("codex");
            fs::write(&path, body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o700);
            fs::set_permissions(&path, perms).unwrap();
            Self(path)
        }
    }

    impl Drop for Script {
        fn drop(&mut self) {
            if let Some(dir) = self.0.parent() {
                let _ = fs::remove_dir_all(dir);
            }
        }
    }

    #[test]
    fn parses_rate_limits_and_profile_into_quota_and_total_only_buckets() {
        let (meters, plan) = parse_rate_limits(serde_json::json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "planType": "plus",
                    "primary": {
                        "usedPercent": 25,
                        "windowDurationMins": 300,
                        "resetsAt": 1730947200
                    },
                    "secondary": {
                        "usedPercent": 50,
                        "windowDurationMins": 10080,
                        "resetsAt": 1731350400
                    }
                }
            }
        }))
        .unwrap();
        assert_eq!(plan.as_deref(), Some("plus"));
        assert_eq!(meters.len(), 2);
        assert_eq!(meters[0].label, "5-hour");
        assert_eq!(meters[0].remaining_percent, Some(75.0));
        assert!(meters[0].resets_at.is_some());
        assert_eq!(meters[1].label, "Weekly");

        let profile = parse_profile(serde_json::json!({
            "summary": {"lifetimeTokens": 1000, "peakDailyTokens": null},
            "dailyUsageBuckets": [
                {"startDate": "2025-01-02", "tokens": 120},
                {"startDate": "2025-01-01", "tokens": 100}
            ]
        }))
        .unwrap();
        assert_eq!(profile.lifetime_tokens, Some(1000));
        assert_eq!(
            profile.buckets.unwrap(),
            vec![
                (NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(), 100),
                (NaiveDate::from_ymd_opt(2025, 1, 2).unwrap(), 120)
            ]
        );
    }

    #[test]
    fn rejects_malformed_profile_and_quota_payloads() {
        assert_eq!(
            parse_profile(serde_json::json!({"summary": {"lifetimeTokens": -1}})).unwrap_err(),
            "remote_malformed"
        );
        assert_eq!(
            parse_profile(serde_json::json!({
                "summary": {},
                "dailyUsageBuckets": [
                    {"startDate": "2025-01-01", "tokens": 1},
                    {"startDate": "2025-01-01", "tokens": 2}
                ]
            }))
            .err()
            .unwrap(),
            "remote_malformed"
        );
        assert_eq!(
            parse_rate_limits(serde_json::json!({
                "rateLimitsByLimitId": {
                    "codex": {"primary": {"usedPercent": 101}}
                }
            }))
            .unwrap_err(),
            "remote_malformed"
        );
    }

    #[test]
    fn app_server_protocol_reads_quota_and_usage_with_bounded_process() {
        let script = Script::new(
            r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r line
IFS= read -r line
printf '%s\n' '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"limitId":"codex","planType":"plus","primary":{"usedPercent":25,"windowDurationMins":300,"resetsAt":1730947200},"secondary":null}}}}'
IFS= read -r line
printf '%s\n' '{"id":3,"result":{"summary":{"lifetimeTokens":220},"dailyUsageBuckets":[{"startDate":"2025-01-01","tokens":100},{"startDate":"2025-01-02","tokens":120}]}}'
IFS= read -r line || true
"#,
        );
        let outcome = run_app_server_inner(script.0.as_os_str(), Duration::from_secs(2)).unwrap();
        let (meters, plan) = parse_rate_limits(outcome.rate_limits.unwrap()).unwrap();
        assert_eq!(plan.as_deref(), Some("plus"));
        assert_eq!(meters[0].remaining_percent, Some(75.0));
        let profile = parse_profile(outcome.usage.unwrap()).unwrap();
        assert_eq!(profile.lifetime_tokens, Some(220));
        assert_eq!(profile.buckets.unwrap().len(), 2);
    }

    #[test]
    fn app_server_timeout_and_auth_errors_are_bounded_and_safe() {
        let sleeper = Script::new("#!/bin/sh\nsleep 30\n");
        let started = Instant::now();
        let error = run_app_server_inner(sleeper.0.as_os_str(), Duration::from_millis(120))
            .err()
            .unwrap();
        assert_eq!(error, "remote_timeout");
        assert!(started.elapsed() < Duration::from_secs(2));

        let auth = Script::new(
            r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r line
IFS= read -r line
printf '%s\n' '{"id":2,"error":{"code":-32603,"message":"401 unauthorized SENTINEL_SECRET"}}'
IFS= read -r line
printf '%s\n' '{"id":3,"error":{"code":-32603,"message":"401 unauthorized SENTINEL_SECRET"}}'
IFS= read -r line || true
"#,
        );
        let outcome = run_app_server_inner(auth.0.as_os_str(), Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.rate_limits.unwrap_err(), "auth_failed");
        assert_eq!(outcome.usage.unwrap_err(), "auth_failed");

        let malformed = Script::new("#!/bin/sh\nIFS= read -r line\nprintf '%s\\n' 'not json'\n");
        assert_eq!(
            run_app_server_inner(malformed.0.as_os_str(), Duration::from_secs(1))
                .err()
                .unwrap(),
            "remote_malformed"
        );
    }

    #[test]
    fn app_server_caps_line_count_line_size_and_total_bytes() {
        for flood in [
            "yes '{}' | head -n 257",
            "head -c 1048577 /dev/zero | tr '\\0' ' '; printf '{}\\n'",
            "for i in 1 2 3 4 5; do head -c 900000 /dev/zero | tr '\\0' ' '; printf '{}\\n'; done",
        ] {
            let script = Script::new(&format!(
                "#!/bin/sh\nread init\n{flood}\nprintf '%s\\n' '{{\"id\":1,\"result\":{{}}}}'\nsleep 4\n"
            ));
            let start = Instant::now();
            let error = run_app_server_inner(script.0.as_os_str(), Duration::from_secs(2))
                .err()
                .unwrap();
            assert_eq!(error, "remote_malformed");
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
}
