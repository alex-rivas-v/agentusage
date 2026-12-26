pub(crate) mod config;

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{ErrorKind, Read, Write},
    os::{fd::AsRawFd, unix::fs::DirBuilderExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use chrono::{DateTime, Days, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::Value;

use super::{
    FetchOutcome, OPENCODE_INTEGRATION, OPENCODE_PROVIDER, QuotaMeter, RemoteSource, ReportedCost,
    Request, fallback, new_source, process, remote_status,
};
use crate::{
    report::Group,
    usage::{Agent, Coverage, Increment, Metrics},
};

const QUOTA_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const EXPORT_URL: &str = "https://opencode.ai/console/api/v2/usage/export?range=";
const INSPECTION_MAX_BYTES: usize = 64 * 1024;
const QUOTA_MAX_BYTES: usize = 64 * 1024;
const EXPORT_MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_GROUPS: usize = 16_384;
const MAX_CSV_ROWS: usize = 500_000;
const MAX_CSV_FIELD: usize = 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(12);
// The CLI limits route uses a 15-second internal deadline; allow startup and WSL overhead.
const CLI_TIMEOUT: Duration = Duration::from_secs(30);
const ME_URL: &str = "https://opencode.ai/console/api/v2/me";
const STATUS_MARKER: &str = "__AGENTUSAGE_HTTP_STATUS__";
const COLUMNS: [&str; 14] = [
    "day",
    "user_type",
    "user_id",
    "user_name",
    "provider",
    "model",
    "requests",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_5m_tokens",
    "cache_write_1h_tokens",
    "cost_micro_cents",
    "cost_usd",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpError {
    Timeout,
    Unavailable,
    Malformed,
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

trait HttpClient {
    fn get(&self, url: &str, bearer: &str, max_bytes: usize) -> Result<HttpResponse, HttpError>;
}

struct CurlClient;

impl HttpClient for CurlClient {
    fn get(&self, url: &str, bearer: &str, max_bytes: usize) -> Result<HttpResponse, HttpError> {
        match self.get_once(url, bearer, max_bytes) {
            Err(HttpError::Timeout | HttpError::Unavailable) => {
                self.get_once(url, bearer, max_bytes)
            }
            result => result,
        }
    }
}

impl CurlClient {
    fn get_once(
        &self,
        url: &str,
        bearer: &str,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        if !(matches!(url, ME_URL | QUOTA_URL)
            || matches!(url.strip_prefix(EXPORT_URL), Some("7d" | "30d" | "90d")))
            || !valid_token(bearer)
        {
            return Err(HttpError::Malformed);
        }
        let executable =
            std::env::var_os("AGENTUSAGE_CURL_BIN").unwrap_or_else(|| OsString::from("curl"));
        let accept = if url.starts_with(EXPORT_URL) {
            "text/csv"
        } else {
            "application/json"
        };
        let config = format!(
            "silent\nshow-error\nproto = \"=https\"\nproto-redir = \"=https\"\nmax-redirs = 0\nconnect-timeout = 5\nmax-time = 10\nnoproxy = \"*\"\nmax-filesize = {max_bytes}\nuser-agent = \"agentusage/{}\"\nheader = \"Authorization: Bearer {bearer}\"\nheader = \"Accept: {accept}\"\nurl = \"{url}\"\nwrite-out = \"{STATUS_MARKER}%{{http_code}}\"\n",
            env!("CARGO_PKG_VERSION")
        );
        let mut command = process::command(&executable);
        command.args(["-q", "--config", "-"]).stdin(Stdio::piped());
        let limit = max_bytes + STATUS_MARKER.len() + 3;
        let (code, output) = capture_stdout(&mut command, limit, HTTP_TIMEOUT, Some(&config))
            .map_err(|reason| match reason {
                "remote_timeout" => HttpError::Timeout,
                "remote_malformed" => HttpError::Malformed,
                _ => HttpError::Unavailable,
            })?;
        curl_response(code, output, max_bytes)
    }
}

fn curl_response(
    code: Option<i32>,
    mut body: Vec<u8>,
    max_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    match code {
        Some(0) => (),
        Some(28) => return Err(HttpError::Timeout),
        _ => return Err(HttpError::Unavailable),
    }
    let marker = STATUS_MARKER.as_bytes();
    let end = body
        .len()
        .checked_sub(marker.len() + 3)
        .ok_or(HttpError::Malformed)?;
    let digits = body[end..]
        .strip_prefix(marker)
        .ok_or(HttpError::Malformed)?;
    if end > max_bytes
        || !digits.iter().all(u8::is_ascii_digit)
        || body[..end].windows(marker.len()).any(|part| part == marker)
    {
        return Err(HttpError::Malformed);
    }
    let status = std::str::from_utf8(digits)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|s| (100..=599).contains(s))
        .ok_or(HttpError::Malformed)?;
    body.truncate(end);
    Ok(HttpResponse { status, body })
}

fn get(
    client: &dyn HttpClient,
    url: &str,
    key: &str,
    limit: usize,
) -> Result<Vec<u8>, &'static str> {
    let response = client.get(url, key, limit).map_err(http_error_reason)?;
    if response.status != 200 {
        return Err(http_status_reason(response.status));
    }
    Ok(response.body)
}

fn verify(client: &dyn HttpClient, key: &str) -> Result<(), &'static str> {
    use serde::de::IgnoredAny;
    use serde_json::value::RawValue;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Inspection<'a> {
        #[serde(borrow)]
        credential: &'a RawValue,
        effective_role: &'a str,
        permissions: &'a str,
        scopes: [&'a str; 1],
        #[serde(rename = "workspace")]
        _workspace: Option<IgnoredAny>,
        #[serde(rename = "links")]
        _links: Option<IgnoredAny>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Credential<'a> {
        kind: &'a str,
        // The field must be present even when the key has no expiry.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        expires_at: Option<&'a str>,
        #[serde(rename = "user")]
        _user: Option<IgnoredAny>,
        #[serde(rename = "service_account")]
        _service_account: Option<IgnoredAny>,
        #[serde(rename = "key_id")]
        _key_id: Option<IgnoredAny>,
        #[serde(rename = "key_prefix")]
        _key_prefix: Option<IgnoredAny>,
    }

    // Serde also accepts positional arrays for structs. Require both JSON objects.
    let body = get(client, ME_URL, key, INSPECTION_MAX_BYTES)?;
    let me: Inspection = serde_json::from_slice(&body).map_err(|_| "invalid_credentials")?;
    let credential: Credential =
        serde_json::from_str(me.credential.get()).map_err(|_| "invalid_credentials")?;
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
        || !me.credential.get().starts_with('{')
        || me.permissions != "restricted"
        || me.scopes != ["usage:read"]
        || !matches!(
            (credential.kind, me.effective_role),
            ("personal_key", "owner" | "admin") | ("service_key", "admin")
        )
        || credential.expires_at.is_some_and(|date| {
            !DateTime::parse_from_rfc3339(date).is_ok_and(|expiry| expiry > Utc::now())
        })
    {
        return Err("invalid_credentials");
    }
    Ok(())
}

pub(super) fn fetch(request: &Request<'_>) -> FetchOutcome {
    let quota_key = env::var("OPENCODE_GO_API_KEY").ok();
    let executable = env::var_os("AGENTUSAGE_OPENCODE_BIN")
        .or_else(|| env::var_os("OPENCODE_BIN"))
        .unwrap_or_else(|| OsString::from("opencode"));
    if matches!(request.group, Group::Sessions) {
        return fetch_quota_only(
            request,
            &CurlClient,
            run_cli_limits(&executable, CLI_TIMEOUT),
            quota_key.as_deref(),
        );
    }
    let Some(range) = select_range(request) else {
        return fallback(
            Agent::OpenCode,
            OPENCODE_PROVIDER,
            OPENCODE_INTEGRATION,
            "remote_unsupported_range",
        );
    };
    let (usage_key, storage_reason) = match config::usage_key() {
        Ok(key) => (key, None),
        Err(reason) => (None, Some(reason)),
    };
    let mut outcome = fetch_with(
        request,
        range,
        &CurlClient,
        run_cli_limits(&executable, CLI_TIMEOUT),
        quota_key.as_deref(),
        usage_key.as_deref(),
    );
    if let Some(reason) = storage_reason {
        outcome.source.reasons.insert(reason);
    }
    outcome
}

fn select_range(request: &Request<'_>) -> Option<&'static str> {
    let today = request.now.date_naive();
    let oldest = today.checked_sub_days(Days::new(89))?;
    if let Some(from) = request.from {
        if from < oldest {
            return None;
        }
        let age = (today - from).num_days();
        if age <= 6 {
            Some("7d")
        } else if age <= 29 {
            Some("30d")
        } else {
            Some("90d")
        }
    } else {
        if let Some(to) = request.to
            && to < oldest
        {
            return None;
        }
        Some("90d")
    }
}

fn apply_quota(
    source: &mut RemoteSource,
    reasons: &mut BTreeSet<&'static str>,
    client: &dyn HttpClient,
    native: Result<Vec<QuotaMeter>, &'static str>,
    quota_key: Option<&str>,
) {
    let quota = native
        .map(|meters| ("opencode-cli", meters))
        .or_else(|reason| {
            let Some(key) = quota_key else {
                return Err(reason);
            };
            let body = get(client, QUOTA_URL, credential(Some(key))?, QUOTA_MAX_BYTES)?;
            parse_quota(&body).map(|meters| (OPENCODE_INTEGRATION, meters))
        });
    match quota {
        Ok((integration, meters)) => {
            source.quota_integration = Some(integration);
            source.quota = meters;
            source.quota_coverage = Coverage::Complete;
        }
        Err(reason) => {
            reasons.insert(reason);
        }
    }
}

fn fetch_quota_only(
    request: &Request<'_>,
    client: &dyn HttpClient,
    native: Result<Vec<QuotaMeter>, &'static str>,
    quota_key: Option<&str>,
) -> FetchOutcome {
    let mut source = new_source(Agent::OpenCode, OPENCODE_PROVIDER, OPENCODE_INTEGRATION);
    source.freshness = Some(request.now);
    let mut reasons = BTreeSet::new();
    apply_quota(&mut source, &mut reasons, client, native, quota_key);
    source.reasons.extend(reasons);
    source.reasons.insert("remote_unsupported_dimension");
    FetchOutcome {
        source,
        status: None,
        records: Vec::new(),
    }
}

fn fetch_with(
    request: &Request<'_>,
    range: &'static str,
    client: &dyn HttpClient,
    native: Result<Vec<QuotaMeter>, &'static str>,
    quota_key: Option<&str>,
    usage_key: Option<&str>,
) -> FetchOutcome {
    let mut source = new_source(Agent::OpenCode, OPENCODE_PROVIDER, OPENCODE_INTEGRATION);
    source.freshness = Some(request.now);
    let mut reasons = BTreeSet::new();
    apply_quota(&mut source, &mut reasons, client, native, quota_key);

    let usage = credential(usage_key).and_then(|key| {
        verify(client, key)?;
        let body = get(
            client,
            &format!("{EXPORT_URL}{range}"),
            key,
            EXPORT_MAX_BYTES,
        )?;
        let parsed = parse_export(&body)?;
        if parsed
            .rows
            .keys()
            .any(|(_, model)| model.as_ref().is_some_and(|s| s.contains(key)))
        {
            return Err("remote_malformed");
        }
        Ok(parsed)
    });
    if matches!(usage, Err("missing_credentials")) {
        reasons.insert("usage_key_missing");
    }

    match usage.and_then(|parsed| apply_export(parsed, &mut source)) {
        Ok((records, usage_reasons)) => {
            source.costs.retain(|cost| {
                request.from.is_none_or(|from| cost.day >= from)
                    && request.to.is_none_or(|to| cost.day <= to)
                    && (request.models.is_empty()
                        || cost
                            .model
                            .as_ref()
                            .is_some_and(|model| request.models.contains(model)))
            });
            source.reasons.extend(reasons);
            source.reasons.extend(usage_reasons.iter().copied());
            let status = remote_status(Agent::OpenCode, true, usage_reasons);
            FetchOutcome {
                source,
                status: Some(status),
                records,
            }
        }
        Err(reason) => {
            reasons.insert(reason);
            source.remote_coverage = Coverage::Unavailable;
            source.reasons.extend(reasons);
            FetchOutcome {
                source,
                status: None,
                records: Vec::new(),
            }
        }
    }
}

fn apply_export(
    parsed: ParsedExport,
    source: &mut super::RemoteSource,
) -> Result<(Vec<Increment>, BTreeSet<&'static str>), &'static str> {
    let mut usage_reasons = BTreeSet::new();
    let mut records = Vec::new();
    let mut costs = Vec::new();
    for ((day, model), totals) in parsed.rows {
        let occurred_at = day.and_hms_opt(0, 0, 0).expect("midnight").and_utc();
        let metrics = normalize_tokens(&totals)?;
        if totals.invalid_label {
            usage_reasons.insert("invalid_label");
        }
        records.push(Increment {
            agent: Agent::OpenCode,
            session_key: "remote".into(),
            event_key: format!("remote:{}:{}", day, model.as_deref().unwrap_or("unknown")),
            occurred_at,
            day: Some(day),
            provider: Some(OPENCODE_PROVIDER.to_owned()),
            model: model.clone(),
            metrics,
        });
        costs.push(ReportedCost::new(
            day,
            OPENCODE_PROVIDER,
            model,
            totals.requests,
            totals.cost_micro_cents,
        ));
    }
    if records.is_empty() {
        return Err("no_records");
    }
    source.costs = costs;
    source.remote_coverage = if usage_reasons.is_empty() {
        Coverage::Complete
    } else {
        Coverage::Partial
    };
    source.coverage = source.remote_coverage;
    source.provenance = "remote";
    source.scope = "workspace";
    source.fallback = false;
    Ok((records, usage_reasons))
}

fn credential(value: Option<&str>) -> Result<&str, &'static str> {
    let value = value.ok_or("missing_credentials")?;
    if value.is_empty() {
        return Err("missing_credentials");
    }
    if !valid_token(value) {
        return Err("invalid_credentials");
    }
    Ok(value)
}

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
}

fn http_status_reason(status: u16) -> &'static str {
    match status {
        401 | 403 => "auth_failed",
        404 => "remote_unsupported",
        408 => "remote_timeout",
        429 | 500..=599 => "remote_unavailable",
        _ => "remote_unavailable",
    }
}

fn http_error_reason(error: HttpError) -> &'static str {
    match error {
        HttpError::Timeout => "remote_timeout",
        HttpError::Unavailable => "remote_unavailable",
        HttpError::Malformed => "remote_malformed",
    }
}

fn parse_quota(body: &[u8]) -> Result<Vec<QuotaMeter>, &'static str> {
    let value: Value = serde_json::from_slice(body).map_err(|_| "remote_malformed")?;
    let usage = value
        .get("usage")
        .and_then(Value::as_object)
        .ok_or("remote_malformed")?;
    let mut meters = Vec::with_capacity(3);
    for (id, label) in [
        ("rolling", "Rolling"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let meter = usage
            .get(id)
            .and_then(Value::as_object)
            .ok_or("remote_malformed")?;
        let percent = meter
            .get("percent")
            .and_then(Value::as_f64)
            .ok_or("remote_malformed")?;
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
            return Err("remote_malformed");
        }
        let resets_at = meter
            .get("resetsAt")
            .and_then(Value::as_str)
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|value| value.with_timezone(&Utc))
            .ok_or("remote_malformed")?;
        let status = match meter.get("status") {
            Some(Value::String(text)) if matches!(text.as_str(), "ok" | "rate-limited") => {
                Some(text.clone())
            }
            Some(Value::String(_)) => return Err("remote_malformed"),
            _ => None,
        };
        meters.push(QuotaMeter {
            id: id.to_owned(),
            label: label.to_owned(),
            status,
            used_percent: Some(percent),
            remaining_percent: Some(100.0 - percent),
            window_minutes: None,
            resets_at: Some(resets_at),
        });
    }
    Ok(meters)
}

#[derive(Default, Debug)]
struct RawTotals {
    requests: u64,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cost_micro_cents: u64,
    invalid_label: bool,
}

#[derive(Debug)]
struct ParsedExport {
    rows: BTreeMap<(NaiveDate, Option<String>), RawTotals>,
}

fn parse_export(body: &[u8]) -> Result<ParsedExport, &'static str> {
    let text = std::str::from_utf8(body).map_err(|_| "remote_malformed")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if body.len() > EXPORT_MAX_BYTES {
        return Err("remote_malformed");
    }
    let mut csv = text;
    let header = csv_row(&mut csv, &[""; COLUMNS.len()])?;
    let mut indices = BTreeMap::new();
    for column in COLUMNS {
        let index = header
            .iter()
            .position(|&value| value == column)
            .ok_or("remote_malformed")?;
        indices.insert(column, index);
    }
    let mut totals: BTreeMap<(NaiveDate, Option<String>), RawTotals> = BTreeMap::new();
    let mut count = 1;
    while !csv.is_empty() {
        count += 1;
        if count > MAX_CSV_ROWS {
            return Err("remote_malformed");
        }
        let row = csv_row(&mut csv, &header)?;
        let provider = row[indices["provider"]];
        // The provider filter is intentionally exact. Other workspace traffic is excluded
        // before any token or cost totals are calculated.
        if provider != OPENCODE_PROVIDER {
            continue;
        }
        let day_text = row[indices["day"]];
        if day_text.len() != 10 {
            return Err("remote_malformed");
        }
        let day =
            NaiveDate::parse_from_str(day_text, "%Y-%m-%d").map_err(|_| "remote_malformed")?;
        if !crate::report::supported_date(&day) {
            return Err("remote_malformed");
        }
        let raw_model = row[indices["model"]];
        let (model, invalid_label) = if valid_label(raw_model) {
            (Some(raw_model.to_owned()), false)
        } else {
            (None, true)
        };
        let requests = parse_u64(row[indices["requests"]]).ok_or("remote_malformed")?;
        let input = parse_u64(row[indices["input_tokens"]]).ok_or("remote_malformed")?;
        let output = parse_u64(row[indices["output_tokens"]]).ok_or("remote_malformed")?;
        let cache_read = parse_u64(row[indices["cache_read_tokens"]]).ok_or("remote_malformed")?;
        let cache_write_5m =
            parse_u64(row[indices["cache_write_5m_tokens"]]).ok_or("remote_malformed")?;
        let cache_write_1h =
            parse_u64(row[indices["cache_write_1h_tokens"]]).ok_or("remote_malformed")?;
        let cost_micro_cents =
            parse_u64(row[indices["cost_micro_cents"]]).ok_or("remote_malformed")?;
        let cost_usd = parse_usd_micro_cents(row[indices["cost_usd"]]).ok_or("remote_malformed")?;
        if cost_usd != cost_micro_cents {
            return Err("remote_malformed");
        }
        let entry = totals.entry((day, model)).or_default();
        entry.requests = entry
            .requests
            .checked_add(requests)
            .ok_or("remote_malformed")?;
        entry.input = entry.input.checked_add(input).ok_or("remote_malformed")?;
        entry.output = entry.output.checked_add(output).ok_or("remote_malformed")?;
        entry.cache_read = entry
            .cache_read
            .checked_add(cache_read)
            .ok_or("remote_malformed")?;
        entry.cache_write_5m = entry
            .cache_write_5m
            .checked_add(cache_write_5m)
            .ok_or("remote_malformed")?;
        entry.cache_write_1h = entry
            .cache_write_1h
            .checked_add(cache_write_1h)
            .ok_or("remote_malformed")?;
        entry.cost_micro_cents = entry
            .cost_micro_cents
            .checked_add(cost_micro_cents)
            .ok_or("remote_malformed")?;
        entry.invalid_label |= invalid_label;
        if totals.len() > MAX_GROUPS {
            return Err("remote_malformed");
        }
    }
    Ok(ParsedExport { rows: totals })
}

fn normalize_tokens(totals: &RawTotals) -> Result<Metrics, &'static str> {
    // Verified CSV column semantics:
    // - input_tokens excludes cache reads and writes;
    // - output_tokens includes reasoning, which is not reported separately;
    // - cache_write_5m_tokens and cache_write_1h_tokens are disjoint write classes.
    let cache_write = totals
        .cache_write_5m
        .checked_add(totals.cache_write_1h)
        .ok_or("remote_malformed")?;
    let input = totals
        .input
        .checked_add(totals.cache_read)
        .and_then(|value| value.checked_add(cache_write))
        .ok_or("remote_malformed")?;
    let output = totals.output;
    let total = input.checked_add(output).ok_or("remote_malformed")?;
    Ok(Metrics {
        input: Some(input),
        output: Some(output),
        cached_input: Some(totals.cache_read),
        cache_write: Some(cache_write),
        reasoning: None,
        reported_total: None,
        total: Some(total),
    })
}

fn parse_u64(value: &str) -> Option<u64> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn parse_usd_micro_cents(value: &str) -> Option<u64> {
    if value.is_empty() || value.len() > 32 {
        return None;
    }
    let (whole, fraction) = value.split_once('.')?;
    if whole.is_empty()
        || fraction.len() < 2
        || fraction.len() > 8
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let whole: u64 = whole.parse().ok()?;
    let mut micro = whole.checked_mul(100_000_000)?;
    let mut scale = 100_000_000u64;
    for byte in fraction.bytes() {
        scale /= 10;
        micro = micro.checked_add(u64::from(byte - b'0').checked_mul(scale)?)?;
    }
    Some(micro)
}

// Borrow only selected fields from the response. Escaped quotes are invalid
// in all accepted labels, dates and numbers, so no unescaping buffer is needed.
fn csv_row<'a>(
    csv: &mut &'a str,
    header: &[&str; COLUMNS.len()],
) -> Result<[&'a str; COLUMNS.len()], &'static str> {
    let mut row = [""; COLUMNS.len()];
    for (column, name) in header.iter().enumerate() {
        let quoted = csv.starts_with('"');
        if quoted {
            *csv = &csv[1..];
        }
        let bytes = csv.as_bytes();
        let mut end = 0;
        while let Some(&byte) = bytes.get(end) {
            if byte == b'"' {
                if !quoted {
                    return Err("remote_malformed");
                }
                if bytes.get(end + 1) != Some(&b'"') {
                    break;
                }
                end += 1;
            } else if !quoted && matches!(byte, b',' | b'\r' | b'\n') {
                break;
            }
            end += 1;
            if end > MAX_CSV_FIELD {
                return Err("remote_malformed");
            }
        }
        if !matches!(*name, "user_id" | "user_name" | "user_type") {
            row[column] = &csv[..end];
        }
        *csv = csv
            .get(end + usize::from(quoted)..)
            .ok_or("remote_malformed")?;
        if column + 1 < row.len() {
            *csv = csv.strip_prefix(',').ok_or("remote_malformed")?;
        } else if !csv.is_empty() {
            *csv = csv
                .strip_prefix("\r\n")
                .or_else(|| csv.strip_prefix(['\r', '\n']))
                .ok_or("remote_malformed")?;
        }
    }
    Ok(row)
}

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

fn parse_limits_output(body: &[u8]) -> Result<Vec<QuotaMeter>, &'static str> {
    #[derive(Deserialize)]
    struct Limits<'a> {
        #[serde(borrow)]
        data: &'a serde_json::value::RawValue,
    }
    #[derive(Deserialize)]
    struct Data {
        go: Option<Value>,
    }
    let limits: Limits = serde_json::from_slice(body).map_err(|_| "remote_malformed")?;
    let data: Option<Data> =
        serde_json::from_str(limits.data.get()).map_err(|_| "remote_malformed")?;
    let data = data.ok_or("missing_credentials")?;
    let go = data
        .go
        .as_ref()
        .and_then(Value::as_object)
        .ok_or("remote_unsupported")?;
    let mut meters = Vec::with_capacity(3);
    for (id, label) in [
        ("rolling", "Rolling"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let meter = go
            .get(id)
            .and_then(Value::as_object)
            .ok_or("remote_malformed")?;
        let percent = meter
            .get("percent")
            .and_then(Value::as_f64)
            .ok_or("remote_malformed")?;
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
            return Err("remote_malformed");
        }
        let limited = meter
            .get("limited")
            .and_then(Value::as_bool)
            .ok_or("remote_malformed")?;
        let milliseconds = meter
            .get("resetsAt")
            .and_then(Value::as_i64)
            .ok_or("remote_malformed")?;
        let resets_at = DateTime::from_timestamp_millis(milliseconds).ok_or("remote_malformed")?;
        meters.push(QuotaMeter {
            id: id.to_owned(),
            label: label.to_owned(),
            status: Some(if limited { "rate-limited" } else { "ok" }.to_owned()),
            used_percent: Some(percent),
            remaining_percent: Some(100.0 - percent),
            window_minutes: None,
            resets_at: Some(resets_at),
        });
    }
    Ok(meters)
}

fn run_cli_limits(executable: &OsStr, timeout: Duration) -> Result<Vec<QuotaMeter>, &'static str> {
    match run_cli_limits_once(executable, timeout, false) {
        Err(
            "remote_unavailable"
            | "remote_unsupported"
            | "remote_malformed"
            | "missing_credentials",
        ) => run_cli_limits_once(executable, timeout, true),
        result => result,
    }
}

fn run_cli_limits_once(
    executable: &OsStr,
    timeout: Duration,
    real_home: bool,
) -> Result<Vec<QuotaMeter>, &'static str> {
    let temp = create_temp_dir(&env::temp_dir())?;
    let mut command = isolated_command(executable, &temp.path, real_home)?;
    command.args([
        "api",
        "--standalone",
        "--log-level",
        "none",
        "get",
        "/api/experimental/usage/limits",
    ]);
    let (status, body) = capture_stdout(&mut command, QUOTA_MAX_BYTES, timeout, None)?;
    if status != Some(0) {
        return Err("remote_unsupported");
    }
    parse_limits_output(&body)
}

fn capture_stdout(
    command: &mut Command,
    max_bytes: usize,
    timeout: Duration,
    input: Option<&str>,
) -> Result<(Option<i32>, Vec<u8>), &'static str> {
    let deadline = Instant::now() + timeout;
    let mut child = process::Group::spawn(command)?;
    if let Some(input) = input {
        let mut stdin = child.0.stdin.take().ok_or("remote_unavailable")?;
        // Never block on a helper that does not consume its stdin configuration.
        if unsafe { libc::fcntl(stdin.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err("remote_unavailable");
        }
        stdin
            .write_all(input.as_bytes())
            .map_err(process::read_error)?;
    }
    let mut output = Vec::new();
    child
        .stdout(deadline)?
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut output)
        .map_err(process::read_error)?;
    if output.len() > max_bytes {
        return Err("remote_malformed");
    }
    Ok((child.wait(deadline)?, output))
}

fn isolated_command(
    executable: &OsStr,
    root: &Path,
    real_home: bool,
) -> Result<Command, &'static str> {
    // The CLI starts its scheduler even in standalone mode. See the pending-work caveat in docs/architecture.md.
    let mut command = process::command(executable);
    let config = root.join("config");
    let work = root.join("work");
    fs::create_dir_all(config.join("opencode"))
        .and_then(|_| fs::create_dir_all(&work))
        .map_err(|_| "remote_unavailable")?;
    // OpenCode must own the live login and share its normal refresh locks.
    let home = env::home_dir().ok_or("remote_unavailable")?;
    let xdg = |name, default| {
        env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(default))
    };
    if let Some(db) = env::var_os("OPENCODE_DB") {
        command.env("OPENCODE_DB", db);
    }
    let home = if real_home {
        env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.clone())
    } else {
        root.to_path_buf()
    };
    command
        .current_dir(work)
        .env("HOME", home)
        .env("TMPDIR", root)
        .env("XDG_DATA_HOME", xdg("XDG_DATA_HOME", ".local/share"))
        .env("XDG_CONFIG_HOME", &config)
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_STATE_HOME", xdg("XDG_STATE_HOME", ".local/state"))
        .env("XDG_RUNTIME_DIR", root)
        .env("BUN_INSTALL_CACHE_DIR", root.join("bun"))
        .env("OPENCODE_CONFIG_DIR", config.join("opencode"))
        .env("OPENCODE_CONFIG_CONTENT", r#"{"automations":false,"providers":{"lmstudio":{"settings":{"baseURL":""}},"ollama":{"settings":{"baseURL":""}},"vllm":{"settings":{"baseURL":""}}}}"#)
        .env("OPENCODE_DISABLE_CLAUDE_CODE", "1")
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
        .env("OPENCODE_CONFIG_PROJECT_DISABLE", "1")
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("OPENCODE_DISABLE_MODELS_FETCH", "1");
    Ok(command)
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn create_temp_dir(root: &Path) -> Result<TempDir, &'static str> {
    if !root.is_absolute() {
        return Err("remote_unavailable");
    }
    for _ in 0..32 {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = root.join(format!(
            "agentusage-opencode-{}-{nanos}-{sequence}",
            std::process::id()
        ));
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(TempDir { path }),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("remote_unavailable"),
        }
    }
    Err("remote_unavailable")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, thread};

    struct FakeHttp {
        responses: BTreeMap<&'static str, Result<HttpResponse, HttpError>>,
        calls: RefCell<Vec<String>>,
    }

    impl FakeHttp {
        fn new() -> Self {
            Self {
                responses: BTreeMap::new(),
                calls: RefCell::new(Vec::new()),
            }
        }

        fn insert_json(&mut self, url: &'static str, body: &str) {
            self.responses.insert(
                url,
                Ok(HttpResponse {
                    status: 200,
                    body: body.as_bytes().to_vec(),
                }),
            );
        }

        fn insert_ok(&mut self, url: &'static str, response: Result<HttpResponse, HttpError>) {
            self.responses.insert(url, response);
        }
    }

    impl HttpClient for FakeHttp {
        fn get(
            &self,
            url: &str,
            _bearer: &str,
            _max_bytes: usize,
        ) -> Result<HttpResponse, HttpError> {
            self.calls.borrow_mut().push(url.to_owned());
            match self.responses.get(url) {
                Some(Ok(response)) => Ok(HttpResponse {
                    status: response.status,
                    body: response.body.clone(),
                }),
                Some(Err(error)) => Err(*error),
                None => Err(HttpError::Unavailable),
            }
        }
    }

    const VALID: &str = r#"{"credential":{"kind":"personal_key","expires_at":null,"user":{"email":"SENTINEL"}},"permissions":"restricted","effective_role":"owner","scopes":["usage:read"]}"#;

    const QUOTA: &str = r#"{"usage":{"rolling":{"status":"ok","percent":30,"resetsAt":"2026-12-17T15:00:00.000Z"},"weekly":{"status":"rate-limited","percent":100,"resetsAt":"2026-12-21T00:00:00.000Z"},"monthly":{"status":"ok","percent":50,"resetsAt":"2027-01-01T00:00:00.000Z"}}}"#;
    const EXPORT_URL_7D: &str = "https://opencode.ai/console/api/v2/usage/export?range=7d";

    fn request(group: Group, from: Option<NaiveDate>) -> Request<'static> {
        Request {
            group,
            models: &[],
            from,
            to: None,
            now: DateTime::parse_from_rfc3339("2026-12-17T12:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        }
    }

    fn csv(rows: &str) -> String {
        format!(
            "day,user_type,user_id,user_name,provider,model,requests,input_tokens,output_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens,cost_micro_cents,cost_usd\r\n{rows}"
        )
    }

    #[test]
    fn only_a_current_usage_read_key_with_an_export_role_can_pass_inspection() {
        let mut http = FakeHttp::new();
        for body in [
            VALID.to_owned(),
            VALID
                .replace("owner", "admin")
                .replace("null", "\"2099-12-31T23:59:59Z\""),
            VALID
                .replace("owner", "admin")
                .replace("personal_key", "service_key")
                .replace("user", "service_account"),
        ] {
            http.insert_json(ME_URL, &body);
            verify(&http, "synthetic").unwrap();
        }
        let mut invalid = vec![
            String::new(),
            "{}".into(),
            "[]".into(),
            VALID.replace("owner", "member"),
            VALID.replace("owner", "unknown"),
            VALID.replace("personal_key", "session"),
            VALID.replace("personal_key", "unknown"),
            VALID.replace(",\"expires_at\":null", ""),
            VALID.replace("null", "\"2000-01-01T00:00:00Z\""),
            VALID.replace("null", "\"invalid\""),
            VALID.replace("null", "null,\"revoked\":true"),
            VALID.replace("restricted", "read"),
            VALID.replace("restricted", "all"),
            VALID.replace("restricted", "custom"),
            VALID.replace("\"permissions\"", "\"permissions\":\"all\",\"permissions\""),
            VALID.replace("\"scopes\"", "\"scopes\":[],\"scopes\""),
            VALID.replace("[\"usage:read\"]", "[]"),
            VALID.replace("[\"usage:read\"]", "\"usage:read\""),
            VALID.replace("usage:read", "usage.read"),
            VALID.replace("usage:read", "models:request"),
            VALID.replace("usage:read", "usage:write"),
        ];
        for extra in [
            "usage:read",
            "members:read",
            "models:request",
            "budgets:write",
            "unknown",
        ] {
            invalid.push(VALID.replace("usage:read", &format!("usage:read\",\"{extra}")));
        }
        for body in invalid {
            http.insert_json(ME_URL, &body);
            assert!(verify(&http, "synthetic").is_err(), "{body}");
        }
    }

    #[test]
    fn failed_reinspection_never_requests_an_export_or_loses_quota() {
        let mut http = FakeHttp::new();
        let state = request(Group::Daily, None);
        for status in [200, 302, 401, 403, 429, 500] {
            http.insert_json(ME_URL, VALID);
            verify(&http, "synthetic").unwrap();
            http.calls.borrow_mut().clear();
            http.insert_ok(
                ME_URL,
                Ok(HttpResponse {
                    status,
                    body: if status == 200 {
                        VALID.replace("restricted", "all").into_bytes()
                    } else {
                        VALID.as_bytes().to_vec()
                    },
                }),
            );
            let result = fetch_with(
                &state,
                "7d",
                &http,
                parse_quota(QUOTA.as_bytes()),
                None,
                Some("synthetic"),
            );
            assert_eq!(*http.calls.borrow(), [ME_URL]);
            assert!(result.source.fallback);
            assert_eq!(result.source.quota.len(), 3);
            assert!(!result.source.reasons.contains("usage_key_missing"));
        }
        http.insert_ok(ME_URL, Err(HttpError::Timeout));
        assert_eq!(verify(&http, "synthetic"), Err("remote_timeout"));
    }

    #[test]
    fn verified_columns_map_inclusive_tokens_and_keep_costs_separate() {
        let totals = RawTotals {
            requests: 3,
            input: 100,
            output: 20,
            cache_read: 50,
            cache_write_5m: 10,
            cache_write_1h: 5,
            cost_micro_cents: 1_612_334_800,
            invalid_label: false,
        };
        let metrics = normalize_tokens(&totals).unwrap();
        assert_eq!(
            metrics,
            Metrics {
                input: Some(165),
                output: Some(20),
                cached_input: Some(50),
                cache_write: Some(15),
                reasoning: None,
                reported_total: None,
                total: Some(185),
            }
        );
        let cost = ReportedCost::new(
            NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
            "opencode-go",
            Some("model-a".into()),
            3,
            1_612_334_800,
        );
        assert_eq!(cost.cost_usd, "16.123348");
        assert!(!serialize_cost(&cost).contains("input"));
    }

    fn serialize_cost(cost: &ReportedCost) -> String {
        serde_json::to_string(cost).unwrap()
    }

    #[test]
    fn documented_endpoints_filter_opencode_go_and_preserve_provenance() {
        let mut http = FakeHttp::new();
        http.insert_json(QUOTA_URL, QUOTA);
        http.insert_json(ME_URL, VALID);
        let body = csv(concat!(
            "2026-12-17,member,SENTINEL_USER,SENTINEL_EMAIL,opencode-go,model-a,2,100,20,50,10,5,1512334800,15.123348\r\n",
            "2026-12-17,member,SENTINEL_USER,SENTINEL_EMAIL,opencode-go,model-a,1,10,2,0,0,0,100000000,1.00\r\n",
            "2026-12-17,service_account,SENTINEL_SERVICE,SENTINEL_NAME,opencode,other-model,100,999999,999999,0,0,0,0,0.00\r\n",
        ));
        http.insert_ok(
            EXPORT_URL_7D,
            Ok(HttpResponse {
                status: 200,
                body: body.into_bytes(),
            }),
        );
        let state = request(
            Group::Daily,
            Some(NaiveDate::from_ymd_opt(2026, 12, 11).unwrap()),
        );
        let outcome = fetch_with(
            &state,
            "7d",
            &http,
            Err("missing_credentials"),
            Some("quota-SENTINEL"),
            Some("usage-SENTINEL"),
        );
        assert_eq!(*http.calls.borrow(), [QUOTA_URL, ME_URL, EXPORT_URL_7D]);
        assert!(!outcome.source.fallback);
        assert_eq!(outcome.source.provenance, "remote");
        assert_eq!(outcome.source.scope, "workspace");
        assert_eq!(outcome.source.remote_scope, "workspace");
        assert_eq!(outcome.source.quota_coverage, Coverage::Complete);
        assert_eq!(outcome.source.quota.len(), 3);
        assert_eq!(
            outcome.status.as_ref().unwrap().coverage,
            Coverage::Complete
        );
        assert_eq!(outcome.records.len(), 1);
        let record = &outcome.records[0];
        assert_eq!(record.provider.as_deref(), Some("opencode-go"));
        assert_eq!(record.model.as_deref(), Some("model-a"));
        assert_eq!(record.metrics.input, Some(175));
        assert_eq!(record.metrics.output, Some(22));
        assert_eq!(record.metrics.cached_input, Some(50));
        assert_eq!(record.metrics.cache_write, Some(15));
        assert_eq!(record.metrics.reasoning, None);
        assert_eq!(record.metrics.total, Some(197));
        assert_eq!(outcome.source.costs.len(), 1);
        assert_eq!(outcome.source.costs[0].requests, 3);
        assert_eq!(outcome.source.costs[0].cost_usd, "16.123348");
        let serialized = serde_json::to_string(&outcome.source).unwrap();
        assert!(!serialized.contains("SENTINEL"));
        assert!(!serialized.contains("quota-SENTINEL"));
        assert!(!serialized.contains("usage-SENTINEL"));
    }

    #[test]
    fn missing_credentials_do_not_make_requests_and_fall_back_local() {
        let http = FakeHttp::new();
        let state = request(Group::Daily, None);
        let outcome = fetch_with(&state, "90d", &http, Err("missing_credentials"), None, None);
        assert!(http.calls.borrow().is_empty());
        assert!(outcome.status.is_none());
        assert!(outcome.source.fallback);
        assert_eq!(outcome.source.provenance, "local");
        assert_eq!(outcome.source.scope, "device");
        assert!(outcome.source.reasons.contains("missing_credentials"));
        assert!(outcome.source.quota.is_empty());
    }

    #[test]
    fn auth_timeout_and_malformed_responses_fall_back_without_leaking() {
        for (quota, usage, expected) in [
            (
                Ok(HttpResponse {
                    status: 403,
                    body: b"SENTINEL_AUTH".to_vec(),
                }),
                Ok(HttpResponse {
                    status: 401,
                    body: b"SENTINEL_AUTH".to_vec(),
                }),
                "auth_failed",
            ),
            (
                Err(HttpError::Timeout),
                Err(HttpError::Timeout),
                "remote_timeout",
            ),
            (
                Ok(HttpResponse {
                    status: 200,
                    body: b"{bad".to_vec(),
                }),
                Ok(HttpResponse {
                    status: 200,
                    body: b"not,a,valid,header\r\n".to_vec(),
                }),
                "remote_malformed",
            ),
        ] {
            let mut http = FakeHttp::new();
            http.insert_ok(QUOTA_URL, quota);
            http.insert_json(ME_URL, VALID);
            http.insert_ok(EXPORT_URL_7D, usage);
            let state = request(Group::Daily, None);
            let outcome = fetch_with(
                &state,
                "7d",
                &http,
                Err("missing_credentials"),
                Some("quota-key"),
                Some("usage-key"),
            );
            assert!(outcome.status.is_none());
            assert!(outcome.source.fallback);
            assert!(
                outcome.source.reasons.contains(expected),
                "{:?}",
                outcome.source.reasons
            );
            assert!(outcome.source.quota.is_empty());
            assert!(outcome.source.costs.is_empty());
            let serialized = serde_json::to_string(&outcome.source).unwrap();
            assert!(!serialized.contains("SENTINEL"));
            assert!(!serialized.contains("quota-key"));
            assert!(!serialized.contains("usage-key"));
        }
    }

    #[test]
    fn quota_survives_usage_failure_and_empty_go_export_falls_back() {
        let mut http = FakeHttp::new();
        http.insert_json(QUOTA_URL, QUOTA);
        http.insert_json(ME_URL, VALID);
        http.insert_ok(
            EXPORT_URL_7D,
            Ok(HttpResponse {
                status: 403,
                body: Vec::new(),
            }),
        );
        let state = request(Group::Daily, None);
        let outcome = fetch_with(
            &state,
            "7d",
            &http,
            Err("missing_credentials"),
            Some("q"),
            Some("u"),
        );
        assert!(outcome.source.fallback);
        assert_eq!(outcome.source.quota.len(), 3);
        assert_eq!(outcome.source.quota_coverage, Coverage::Complete);
        assert!(outcome.source.reasons.contains("auth_failed"));

        let mut http = FakeHttp::new();
        http.insert_json(QUOTA_URL, QUOTA);
        http.insert_json(ME_URL, VALID);
        let other_only = csv("2026-12-17,member,u,e,opencode,other-model,1,10,2,0,0,0,0,0.00\r\n");
        http.insert_ok(
            EXPORT_URL_7D,
            Ok(HttpResponse {
                status: 200,
                body: other_only.into_bytes(),
            }),
        );
        let outcome = fetch_with(
            &state,
            "7d",
            &http,
            Err("missing_credentials"),
            Some("q"),
            Some("u"),
        );
        assert!(outcome.status.is_none());
        assert!(outcome.source.fallback);
        assert!(outcome.source.reasons.contains("no_records"));
    }

    #[test]
    fn unsupported_dimensions_and_old_ranges_fall_back_without_network() {
        let http = FakeHttp::new();
        let quota = parse_quota(QUOTA.as_bytes()).unwrap();
        let outcome = fetch_quota_only(
            &request(Group::Sessions, None),
            &http,
            Ok(quota),
            Some("quota-SENTINEL"),
        );
        assert!(
            outcome
                .source
                .reasons
                .contains("remote_unsupported_dimension")
        );
        assert!(outcome.status.is_none());
        assert_eq!(outcome.source.quota_coverage, Coverage::Complete);
        assert_eq!(outcome.source.quota.len(), 3);
        assert!(http.calls.borrow().is_empty());

        let old = request(
            Group::Daily,
            Some(NaiveDate::from_ymd_opt(2025, 1, 1).unwrap()),
        );
        let outcome = fetch(&old);
        assert!(outcome.source.reasons.contains("remote_unsupported_range"));
        assert!(outcome.status.is_none());
    }

    #[test]
    fn csv_parser_handles_crlf_bom_quotes_and_rejects_bad_shapes() {
        let text = "\u{feff}day,user_type,user_id,user_name,provider,model,requests,input_tokens,output_tokens,cache_read_tokens,cache_write_5m_tokens,cache_write_1h_tokens,cost_micro_cents,cost_usd\r\n2026-12-17,member,\"u,1\",\"name \"\"quoted\"\"\",opencode-go,\"model-a\",1,10,2,0,0,0,100000000,1.00\r\n";
        let parsed = parse_export(text.as_bytes()).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        let mut csv = text.split_once('\n').unwrap().1;
        let row = csv_row(&mut csv, &COLUMNS).unwrap();
        assert_eq!(&row[1..4], &["", "", ""]);
        assert_eq!(row[5], "model-a");
        assert!(parse_export(b"a,b\n\"unterminated").is_err());
        assert!(parse_export(text.replace("\"model-a\"", "\"model-a\"x").as_bytes()).is_err());
    }

    #[test]
    fn limits_parse_millisecond_resets_and_limited_status() {
        let body = br#"{"location":{"directory":"/tmp"},"data":{"workspace":{"id":"SENTINEL_WORKSPACE"},"go":{"rolling":{"percent":1,"limited":false,"resetsAt":1797545219000},"weekly":{"percent":84,"limited":true,"resetsAt":1797811200000},"monthly":{"percent":47,"limited":false,"resetsAt":1799229612000}},"budgets":[]}}"#;
        let meters = parse_limits_output(body).unwrap();
        assert_eq!(meters.len(), 3);
        assert_eq!(meters[0].label, "Rolling");
        assert_eq!(meters[0].remaining_percent, Some(99.0));
        assert_eq!(meters[0].status.as_deref(), Some("ok"));
        assert_eq!(
            meters[0].resets_at,
            DateTime::from_timestamp_millis(1797545219000)
        );
        assert_eq!(meters[1].label, "Weekly");
        assert_eq!(meters[1].status.as_deref(), Some("rate-limited"));
        assert_eq!(meters[2].label, "Monthly");
        assert_eq!(
            parse_limits_output(br#"{"data":null}"#).unwrap_err(),
            "missing_credentials"
        );
        assert_eq!(
            parse_limits_output(br#"{"data":{}}"#).unwrap_err(),
            "remote_unsupported"
        );
        let bad_ms = br#"{"data":{"go":{"rolling":{"percent":1,"limited":false,"resetsAt":"1797545219"},"weekly":{"percent":84,"limited":true,"resetsAt":1797811200000},"monthly":{"percent":47,"limited":false,"resetsAt":1799229612000}}}}"#;
        assert_eq!(parse_limits_output(bad_ms).unwrap_err(), "remote_malformed");
        let serialized = serde_json::to_string(&meters).unwrap();
        assert!(!serialized.contains("SENTINEL_WORKSPACE"));
    }

    static NEXT_SCRIPT: AtomicU64 = AtomicU64::new(0);

    struct Script(PathBuf);

    impl Script {
        fn new(body: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "agentusage-remote-opencode-test-{}-{}",
                std::process::id(),
                NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let path = dir.join("opencode");
            fs::write(&path, body).unwrap();
            let mut permissions = fs::metadata(&path).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o700);
            fs::set_permissions(&path, permissions).unwrap();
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

    fn scratch_root(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "agentusage-remote-opencode-root-{}-{}-{name}",
            std::process::id(),
            NEXT_SCRIPT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn native_quota_retries_with_real_home_when_wrapper_requires_it() {
        let script = Script::new(
            r#"#!/bin/sh
case "$HOME" in
  */agentusage-opencode-*) exit 77 ;;
esac
printf '%s' '{"location":{},"data":{"go":{"rolling":{"percent":10,"limited":false,"resetsAt":1797545219000},"weekly":{"percent":20,"limited":false,"resetsAt":1797811200000},"monthly":{"percent":30,"limited":false,"resetsAt":1799229612000}}}}'
"#,
        );
        let meters = run_cli_limits(script.0.as_os_str(), Duration::from_secs(2)).unwrap();
        assert_eq!(meters.len(), 3);
    }

    #[test]
    fn native_quota_deadline_exceeds_provider_cli_internal_limit() {
        assert!(CLI_TIMEOUT > Duration::from_secs(15));
    }

    #[test]
    fn cli_limits_bound_output_time_env_and_cleanup() {
        let quota_script = Script::new(
            r#"#!/bin/sh
if [ -n "$OPENCODE_GO_API_KEY" ] || [ -n "$OPENCODE_USAGE_KEY" ]; then exit 91; fi
printf '%s' '{"data":{"go":{"rolling":{"percent":10,"limited":false,"resetsAt":1797545219000},"weekly":{"percent":20,"limited":false,"resetsAt":1797811200000},"monthly":{"percent":30,"limited":false,"resetsAt":1799229612000}}}}'
"#,
        );
        let meters = run_cli_limits(quota_script.0.as_os_str(), Duration::from_secs(2)).unwrap();
        assert_eq!(meters.len(), 3);
        assert_eq!(meters[0].remaining_percent, Some(90.0));

        let slow = Script::new("#!/bin/sh\nsleep 5\n");
        let started = Instant::now();
        assert_eq!(
            run_cli_limits(slow.0.as_os_str(), Duration::from_millis(250)).unwrap_err(),
            "remote_timeout"
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let oversized = Script::new("#!/bin/sh\nhead -c 70000 /dev/zero | tr '\\0' 'A'\n");
        assert_eq!(
            run_cli_limits(oversized.0.as_os_str(), Duration::from_secs(2)).unwrap_err(),
            "remote_malformed"
        );
    }

    #[test]
    fn curl_only_accepts_a_single_exact_trailer_and_bounded_body() {
        let response = |size, tail: &str| {
            let mut data = QUOTA.as_bytes().to_vec();
            data.resize(size, b' ');
            data.extend_from_slice(tail.as_bytes());
            curl_response(Some(0), data, QUOTA_MAX_BYTES)
        };
        let suffix = format!("{STATUS_MARKER}200");
        let exact = response(QUOTA_MAX_BYTES, &suffix).unwrap();
        assert_eq!(parse_quota(&exact.body).unwrap().len(), 3);
        for extra in [1, 10] {
            assert!(matches!(
                response(QUOTA_MAX_BYTES + extra, &suffix),
                Err(HttpError::Malformed)
            ));
        }
        for tail in ["", "20", "0200", "200\n", "2x0", "000", "600", "200extra"] {
            assert!(response(QUOTA.len(), &format!("{STATUS_MARKER}{tail}")).is_err());
        }
        assert!(response(QUOTA.len(), &suffix.repeat(2)).is_err());
    }

    #[test]
    fn inherited_stdout_and_session_escape_cannot_outlive_deadline() {
        let root = scratch_root("pipes");
        for prefix in ["", "setsid "] {
            let marker = root.join("orphan");
            let script = Script::new(&format!(
                "#!/bin/sh\n{prefix}sh -c 'sleep 0.6; touch {}' &\nexit 0\n",
                marker.display()
            ));
            let start = Instant::now();
            let result = run_cli_limits(script.0.as_os_str(), Duration::from_millis(120));
            assert!(result.is_err());
            assert!(start.elapsed() < Duration::from_millis(550));
        }
        thread::sleep(Duration::from_millis(650));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn large_export_projects_one_row_at_a_time_and_caps_distinct_groups() {
        let line = "2026-12-17,member,SENTINEL,\"name, \"\"private\"\"\",opencode-go,a,1,1,2,0,0,0,0,0.00\n";
        let mut data = csv("");
        for _ in 0..100_000 {
            data.push_str(line);
        }
        let result = parse_export(data.as_bytes()).unwrap();
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows.values().next().unwrap().requests, 100_000);
        let mut data = csv("");
        for id in 0..=MAX_GROUPS {
            data.push_str(&line.replace(",a,", &format!(",a{id},")));
        }
        assert!(parse_export(data.as_bytes()).is_err());
        assert!(
            parse_export(csv(&line.replace("SENTINEL", &"x".repeat(MAX_CSV_FIELD + 1))).as_bytes())
                .is_err()
        );
    }
}
