use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use clap::ValueEnum;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Agent {
    ClaudeCode,
    Codex,
    #[serde(rename = "opencode")]
    #[value(name = "opencode")]
    OpenCode,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Complete,
    Partial,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached_input: Option<u64>,
    pub cache_write: Option<u64>,
    pub reasoning: Option<u64>,
    pub reported_total: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Overflow;

pub fn sum(a: Option<u64>, b: Option<u64>) -> Result<Option<u64>, Overflow> {
    match (a, b) {
        (Some(a), Some(b)) => a.checked_add(b).map(Some).ok_or(Overflow),
        _ => Ok(None),
    }
}

impl Metrics {
    pub fn checked_add(self, other: Self) -> Result<Self, Overflow> {
        Ok(Self {
            input: sum(self.input, other.input)?,
            output: sum(self.output, other.output)?,
            cached_input: sum(self.cached_input, other.cached_input)?,
            cache_write: sum(self.cache_write, other.cache_write)?,
            reasoning: sum(self.reasoning, other.reasoning)?,
            reported_total: sum(self.reported_total, other.reported_total)?,
            total: sum(self.total, other.total)?,
        })
    }
}

// Source identities stay in memory and only the report types are serialized.
#[allow(dead_code)]
pub struct Increment {
    pub agent: Agent,
    pub session_key: String,
    pub event_key: String,
    pub occurred_at: DateTime<Utc>,
    /// Provider-reported UTC calendar day for remote daily aggregates.
    pub day: Option<NaiveDate>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub metrics: Metrics,
}

pub enum UsageRecord {
    Increment(Increment),
    Unattributed {
        agent: Agent,
        session_key: String,
        metrics: Metrics,
    },
}

#[derive(Debug, Serialize)]
pub struct ScanStatus {
    pub agent: Agent,
    pub coverage: Coverage,
    pub reasons: BTreeSet<&'static str>,
    pub duplicates: u64,
    pub invalid: u64,
    pub excluded: u64,
}

impl ScanStatus {
    pub fn new(agent: Agent) -> Self {
        Self {
            agent,
            coverage: Coverage::Unavailable,
            reasons: BTreeSet::new(),
            duplicates: 0,
            invalid: 0,
            excluded: 0,
        }
    }

    pub fn finish(mut self, accepted: bool) -> Self {
        self.coverage = if !accepted {
            if self.reasons.is_empty() {
                self.reasons.insert("no_records");
            }
            Coverage::Unavailable
        } else if self.reasons.is_empty() {
            Coverage::Complete
        } else {
            Coverage::Partial
        };
        self
    }

    pub fn invalid(&mut self) {
        self.invalid += 1;
        self.reasons.insert("invalid_record");
    }

    pub fn exclude(&mut self, reason: &'static str) {
        self.excluded += 1;
        self.reasons.insert(reason);
    }
}
