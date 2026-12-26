mod codex;
mod opencode;
mod process;

pub(crate) use opencode::config;

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use serde::Serialize;

use crate::{
    report::Group,
    usage::{Agent, Coverage, Increment, ScanStatus},
};

pub const CODEX_INTEGRATION: &str = "codex-app-server";
pub const OPENCODE_INTEGRATION: &str = "opencode-go-api";
pub const CODEX_PROVIDER: &str = "codex";
pub const OPENCODE_PROVIDER: &str = "opencode-go";

#[derive(Clone, Debug, Serialize)]
pub struct QuotaMeter {
    pub id: String,
    pub label: String,
    pub status: Option<String>,
    pub used_percent: Option<f64>,
    pub remaining_percent: Option<f64>,
    pub window_minutes: Option<u64>,
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReportedCost {
    pub day: NaiveDate,
    pub provider: String,
    pub model: Option<String>,
    pub requests: u64,
    pub cost_micro_cents: u64,
    pub cost_usd: String,
}

impl ReportedCost {
    pub fn new(
        day: NaiveDate,
        provider: &str,
        model: Option<String>,
        requests: u64,
        cost_micro_cents: u64,
    ) -> Self {
        Self {
            day,
            provider: provider.to_owned(),
            model,
            requests,
            cost_micro_cents,
            cost_usd: format_micro_cents(cost_micro_cents),
        }
    }
}

pub fn format_micro_cents(micro_cents: u64) -> String {
    format_micro_cents_u128(u128::from(micro_cents))
}

pub fn format_micro_cents_u128(micro_cents: u128) -> String {
    let whole = micro_cents / 100_000_000;
    let fraction = micro_cents % 100_000_000;
    let mut digits = format!("{fraction:08}");
    while digits.len() > 2 && digits.ends_with('0') {
        digits.pop();
    }
    format!("{whole}.{digits}")
}

pub fn format_micro_cents_2(micro_cents: u128) -> String {
    let cents = (micro_cents + 500_000) / 1_000_000;
    format!("{}.{:02}", cents / 100, cents % 100)
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteSource {
    pub agent: Agent,
    pub provider: &'static str,
    pub integration: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_integration: Option<&'static str>,
    /// Provenance of the metrics selected for report rows: `remote` or `local`.
    pub provenance: &'static str,
    /// Account, workspace, or local device scope of the selected metrics.
    pub scope: &'static str,
    pub bucket_timezone: &'static str,
    /// Account or workspace scope of the remote integration, even on local fallback.
    pub remote_scope: &'static str,
    /// True when remote usage was unavailable and report rows come from local files.
    pub fallback: bool,
    /// Coverage of the selected usage authority.
    pub coverage: Coverage,
    /// Coverage of the remote usage observation itself.
    pub remote_coverage: Coverage,
    /// Coverage of the remote quota observation itself.
    pub quota_coverage: Coverage,
    pub freshness: Option<DateTime<Utc>>,
    pub reasons: BTreeSet<&'static str>,
    pub plan: Option<String>,
    pub lifetime_tokens: Option<u64>,
    pub quota: Vec<QuotaMeter>,
    pub costs: Vec<ReportedCost>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RemoteReport {
    pub calendar: &'static str,
    pub sources: Vec<RemoteSource>,
}

pub struct FetchOutcome {
    pub source: RemoteSource,
    /// Present only when remote usage is selected as the authority for this agent.
    pub status: Option<ScanStatus>,
    pub records: Vec<Increment>,
}

pub struct Request<'a> {
    pub group: Group,
    pub models: &'a [String],
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub now: DateTime<Utc>,
}

fn fetch_once(agent: Agent, request: &Request<'_>) -> Option<FetchOutcome> {
    match agent {
        Agent::Codex => Some(codex::fetch(request)),
        Agent::OpenCode => Some(opencode::fetch(request)),
        Agent::ClaudeCode => None,
    }
}

pub fn fetch(agent: Agent, request: &Request<'_>) -> Option<FetchOutcome> {
    let first = fetch_once(agent, request);
    let transient = first.as_ref().is_some_and(|outcome| {
        outcome
            .source
            .reasons
            .iter()
            .any(|reason| matches!(*reason, "remote_timeout" | "remote_unavailable"))
    });
    if transient {
        fetch_once(agent, request)
    } else {
        first
    }
}

pub fn unavailable(agent: Agent) -> Option<FetchOutcome> {
    match agent {
        Agent::Codex => Some(fallback(
            agent,
            CODEX_PROVIDER,
            CODEX_INTEGRATION,
            "remote_unavailable",
        )),
        Agent::OpenCode => Some(fallback(
            agent,
            OPENCODE_PROVIDER,
            OPENCODE_INTEGRATION,
            "remote_unavailable",
        )),
        Agent::ClaudeCode => None,
    }
}

fn new_source(agent: Agent, provider: &'static str, integration: &'static str) -> RemoteSource {
    RemoteSource {
        agent,
        provider,
        integration,
        quota_integration: None,
        provenance: "local",
        scope: "device",
        bucket_timezone: "utc",
        remote_scope: match agent {
            Agent::Codex => "account",
            Agent::OpenCode => "workspace",
            Agent::ClaudeCode => "device",
        },
        fallback: true,
        coverage: Coverage::Unavailable,
        remote_coverage: Coverage::Unavailable,
        quota_coverage: Coverage::Unavailable,
        freshness: None,
        reasons: BTreeSet::new(),
        plan: None,
        lifetime_tokens: None,
        quota: Vec::new(),
        costs: Vec::new(),
    }
}

fn fallback(
    agent: Agent,
    provider: &'static str,
    integration: &'static str,
    reason: &'static str,
) -> FetchOutcome {
    let mut source = new_source(agent, provider, integration);
    source.reasons.insert(reason);
    FetchOutcome {
        source,
        status: None,
        records: Vec::new(),
    }
}

fn remote_status(agent: Agent, accepted: bool, reasons: BTreeSet<&'static str>) -> ScanStatus {
    let mut status = ScanStatus::new(agent);
    status.reasons = reasons;
    status.finish(accepted)
}
