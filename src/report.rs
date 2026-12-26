use std::{collections::BTreeMap, path::Path};

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, Utc};
use clap::ValueEnum;
use serde::Serialize;

use crate::{
    adapters, remote,
    usage::{Agent, Coverage, Metrics, Overflow, ScanStatus, UsageRecord},
};

const MAX_CALENDAR_ROWS: i32 = 10_000;

pub fn supported_date(day: &NaiveDate) -> bool {
    (1..=9999).contains(&day.year())
}

impl From<Overflow> for &'static str {
    fn from(_: Overflow) -> Self {
        "Token sum overflow."
    }
}

#[derive(Clone, Copy, Default, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
    #[default]
    Local,
    Utc,
}

impl Zone {
    pub fn day(self, instant: DateTime<Utc>) -> NaiveDate {
        match self {
            Self::Local => instant.with_timezone(&Local).date_naive(),
            Self::Utc => instant.date_naive(),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Utc => "utc",
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Daily,
    Chart,
    Overview,
    Weekly,
    Monthly,
    Sessions,
    Models,
    Agents,
}

impl Group {
    pub fn name(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Chart => "chart",
            Self::Overview => "overview",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Sessions => "sessions",
            Self::Models => "models",
            Self::Agents => "agents",
        }
    }

    fn period_index(self, day: NaiveDate) -> i32 {
        match self {
            Self::Daily | Self::Chart | Self::Overview => day.num_days_from_ce(),
            // 0001-01-01 was a Monday.
            Self::Weekly => (day.num_days_from_ce() - 1) / 7,
            Self::Monthly => day.year() * 12 + day.month0() as i32,
            _ => unreachable!("calendar report"),
        }
    }

    fn period_end(self, day: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Daily | Self::Chart | Self::Overview => Some(day),
            Self::Weekly => Some(
                day.checked_add_days(Days::new(u64::from(
                    6 - day.weekday().num_days_from_monday(),
                )))
                .unwrap_or(NaiveDate::MAX),
            ),
            Self::Monthly => Some(
                day.with_day(1)
                    .and_then(|start| start.checked_add_months(Months::new(1)))
                    .and_then(|next| next.pred_opt())
                    .unwrap_or(NaiveDate::MAX),
            ),
            _ => None,
        }
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
enum GroupKey {
    Day(NaiveDate),
    Session(Agent, u64),
    Model((bool, Option<String>), (bool, Option<String>)),
    Agent(Agent),
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum RowKey {
    Calendar {
        from: NaiveDate,
        to: NaiveDate,
        in_progress: bool,
    },
    Session {
        agent: Agent,
        session: String,
    },
    Model {
        provider: Option<String>,
        model: Option<String>,
    },
    Agent {
        agent: Agent,
    },
}

#[derive(Serialize)]
pub struct CacheHitRatio {
    pub numerator: u64,
    pub denominator: u64,
}

#[derive(Serialize)]
pub struct AgentDay {
    pub agent: Agent,
    pub coverage: Coverage,
    pub metrics: Metrics,
}

#[derive(Serialize)]
pub struct Row {
    pub key: RowKey,
    pub coverage: Coverage,
    pub metrics: Metrics,
    pub cache_hit_ratio: Option<CacheHitRatio>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentDay>>,
    #[serde(skip)]
    pub agent_breakdown: Option<Vec<AgentDay>>,
    #[serde(skip)]
    pub latest: Option<DateTime<Utc>>,
}

impl Row {
    fn new(key: RowKey, coverage: Coverage, metrics: Metrics) -> Self {
        let cache_hit_ratio = metrics
            .cached_input
            .zip(metrics.input)
            .filter(|&(_, input)| input != 0)
            .map(|(numerator, denominator)| CacheHitRatio {
                numerator,
                denominator,
            });
        Self {
            key,
            coverage,
            metrics,
            cache_hit_ratio,
            agents: None,
            agent_breakdown: None,
            latest: None,
        }
    }
}

#[derive(Serialize)]
pub struct Residual {
    pub agent: Agent,
    pub session: String,
    reason: &'static str,
    pub metrics: Metrics,
}

#[derive(Serialize)]
pub struct Report {
    schema_version: &'static str,
    pub command: Group,
    pub timezone: Zone,
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub coverage: Coverage,
    pub sources: Vec<ScanStatus>,
    pub rows: Vec<Row>,
    pub unattributed: Vec<Residual>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<remote::RemoteReport>,
}

impl Report {
    pub fn calendar_note(&self) -> Option<&'static str> {
        match self.remote.as_ref()?.calendar {
            "codex_native" => Some("Codex days use an undocumented timezone."),
            "mixed_by_date_label" => {
                Some("Totals match date labels. Codex day boundaries may differ from UTC.")
            }
            _ => None,
        }
    }
}

pub struct Selection<'a> {
    pub sources: &'a [Agent],
    pub models: &'a [String],
    pub from: Option<NaiveDate>,
    pub to: Option<NaiveDate>,
    pub timezone: Zone,
    pub remote: bool,
}

fn add(target: &mut Option<Metrics>, metrics: Metrics) -> Result<(), Overflow> {
    *target = Some(match *target {
        Some(previous) => previous.checked_add(metrics)?,
        None => metrics,
    });
    Ok(())
}

#[derive(Default)]
struct Aggregate {
    metrics: Option<Metrics>,
    contributors: usize,
    partial: bool,
    agents: Vec<AgentDay>,
    latest: Option<DateTime<Utc>>,
}

pub fn build(
    group: Group,
    selection: Selection<'_>,
    root: Option<&Path>,
    now: DateTime<Utc>,
) -> Result<Report, &'static str> {
    let Selection {
        sources,
        models,
        from,
        to,
        timezone,
        remote: remote_enabled,
    } = selection;
    let mut report = Report {
        schema_version: "0.0.3",
        command: group,
        timezone,
        from,
        to,
        coverage: Coverage::Unavailable,
        sources: Vec::new(),
        rows: Vec::new(),
        unattributed: Vec::new(),
        remote: remote_enabled.then(|| remote::RemoteReport {
            calendar: "utc",
            sources: Vec::new(),
        }),
    };
    let mut groups = BTreeMap::<GroupKey, Aggregate>::new();
    let mut first = None::<NaiveDate>;
    let mut last = None::<NaiveDate>;
    let mut session_number = 0u64;
    let mut last_session = None;
    let remote_outcomes: Vec<_> = if remote_enabled {
        let request = remote::Request {
            group,
            models,
            from,
            to,
            now,
        };
        let request = &request;
        std::thread::scope(|scope| {
            let handles: Vec<_> = sources
                .iter()
                .map(|&source| (source, scope.spawn(move || remote::fetch(source, request))))
                .collect();
            handles
                .into_iter()
                .map(|(source, handle)| {
                    handle
                        .join()
                        .unwrap_or_else(|_| remote::unavailable(source))
                })
                .collect()
        })
    } else {
        sources.iter().map(|_| None).collect()
    };
    for (&source, remote_outcome) in sources.iter().zip(remote_outcomes) {
        let mut remote_fallback = None;
        if let Some(outcome) = remote_outcome {
            if let Some(mut status) = outcome.status {
                let mut source_groups = BTreeMap::new();
                let mut usable = false;
                let mut bad_dates = 0u64;
                for record in outcome.records {
                    let day = record
                        .day
                        .unwrap_or_else(|| timezone.day(record.occurred_at));
                    if !supported_date(&day) {
                        bad_dates += 1;
                        continue;
                    }
                    usable = true;
                    if !models.is_empty()
                        && record
                            .model
                            .as_ref()
                            .is_none_or(|model| !models.contains(model))
                    {
                        continue;
                    }
                    if from.is_none_or(|bound| day >= bound) && to.is_none_or(|bound| day <= bound)
                    {
                        first = Some(first.map_or(day, |old| old.min(day)));
                        last = Some(last.map_or(day, |old| old.max(day)));
                        let key = match group {
                            Group::Daily
                            | Group::Chart
                            | Group::Overview
                            | Group::Weekly
                            | Group::Monthly => GroupKey::Day(day),
                            Group::Models => GroupKey::Model(
                                (record.provider.is_none(), record.provider),
                                (record.model.is_none(), record.model),
                            ),
                            Group::Agents => GroupKey::Agent(record.agent),
                            Group::Sessions => unreachable!("remote sessions are unsupported"),
                        };
                        add(source_groups.entry(key).or_default(), record.metrics)?;
                    }
                }
                if bad_dates != 0 {
                    status.excluded += bad_dates;
                    status.reasons.insert("missing_time");
                    status = status.finish(usable);
                }
                for (key, metrics) in source_groups {
                    let aggregate = groups.entry(key).or_default();
                    if let Some(metrics) = metrics {
                        add(&mut aggregate.metrics, metrics)?;
                        aggregate.contributors += 1;
                        aggregate.partial |= status.coverage != Coverage::Complete;
                        if matches!(
                            group,
                            Group::Chart
                                | Group::Overview
                                | Group::Daily
                                | Group::Weekly
                                | Group::Monthly
                        ) {
                            aggregate.agents.push(AgentDay {
                                agent: source,
                                metrics,
                                coverage: status.coverage,
                            });
                        }
                    }
                }
                if let Some(remote_report) = &mut report.remote {
                    if source == Agent::Codex {
                        remote_report.calendar = if sources.len() == 1 {
                            "codex_native"
                        } else {
                            "mixed_by_date_label"
                        };
                    }
                    remote_report.sources.push(outcome.source);
                }
                report.sources.push(status);
                continue;
            }
            remote_fallback = Some(outcome.source);
        }
        let mut source_groups =
            BTreeMap::<GroupKey, (Option<Metrics>, Option<DateTime<Utc>>)>::new();
        let mut bad_dates = 0;
        let mut usable = false;
        let mut status = adapters::scan(source, root, |usage| {
            // Adapters emit contiguous sessions in key order, before filtering.
            let (agent, key) = match &usage {
                UsageRecord::Increment(record) => (record.agent, &record.session_key),
                UsageRecord::Unattributed {
                    agent, session_key, ..
                } => (*agent, session_key),
            };
            if last_session
                .as_ref()
                .is_none_or(|(a, k)| *a != agent || k != key)
            {
                last_session = Some((agent, key.clone()));
                session_number += 1;
            }
            let record = match usage {
                UsageRecord::Increment(record) => record,
                UsageRecord::Unattributed { metrics, .. } => {
                    usable = true;
                    report.unattributed.push(Residual {
                        agent,
                        session: format!("s{session_number}"),
                        reason: "session_residual",
                        metrics,
                    });
                    return Ok(());
                }
            };
            let day = record
                .day
                .unwrap_or_else(|| timezone.day(record.occurred_at));
            if !supported_date(&day) {
                bad_dates += 1;
                return Ok(());
            }
            usable = true;
            if !models.is_empty()
                && record
                    .model
                    .as_ref()
                    .is_none_or(|model| !models.contains(model))
            {
                return Ok(());
            }
            if from.is_none_or(|bound| day >= bound) && to.is_none_or(|bound| day <= bound) {
                first = Some(first.map_or(day, |old| old.min(day)));
                last = Some(last.map_or(day, |old| old.max(day)));
                let key = match group {
                    Group::Daily
                    | Group::Chart
                    | Group::Overview
                    | Group::Weekly
                    | Group::Monthly => GroupKey::Day(day),
                    Group::Sessions => GroupKey::Session(agent, session_number),
                    Group::Models => GroupKey::Model(
                        (record.provider.is_none(), record.provider),
                        (record.model.is_none(), record.model),
                    ),
                    Group::Agents => GroupKey::Agent(agent),
                };
                let entry = source_groups.entry(key).or_default();
                add(&mut entry.0, record.metrics)?;
                let occurred_at = record.occurred_at;
                if entry.1.is_none_or(|latest| occurred_at > latest) {
                    entry.1 = Some(occurred_at);
                }
            }
            Ok(())
        })?;
        if bad_dates != 0 {
            status.excluded += bad_dates;
            status.reasons.insert("missing_time");
            status = status.finish(usable);
        }
        for (key, (metrics, latest)) in source_groups {
            let aggregate = groups.entry(key).or_default();
            if let Some(latest) = latest
                && aggregate.latest.is_none_or(|old| latest > old)
            {
                aggregate.latest = Some(latest);
            }
            if let Some(metrics) = metrics {
                add(&mut aggregate.metrics, metrics)?;
                aggregate.contributors += 1;
                aggregate.partial |= status.coverage != Coverage::Complete;
                if matches!(
                    group,
                    Group::Chart | Group::Overview | Group::Daily | Group::Weekly | Group::Monthly
                ) {
                    aggregate.agents.push(AgentDay {
                        agent: source,
                        metrics,
                        coverage: status.coverage,
                    });
                }
            }
        }
        if let Some(mut remote_source) = remote_fallback {
            remote_source.provenance = "local";
            remote_source.scope = "device";
            remote_source.fallback = true;
            remote_source.coverage = status.coverage;
            remote_source.reasons.insert("local_fallback");
            if let Some(remote_report) = &mut report.remote {
                remote_report.sources.push(remote_source);
            }
        }
        report.sources.push(status);
    }
    report.from = from.or(first);
    report.to = to.or(last);

    if matches!(
        group,
        Group::Daily | Group::Chart | Group::Overview | Group::Weekly | Group::Monthly
    ) {
        if let (Some(start), Some(end)) = (report.from, report.to) {
            if group.period_index(end) - group.period_index(start) >= MAX_CALENDAR_ROWS {
                return Err("Too many calendar rows. Narrow the date range.");
            }
            report.rows =
                calendar_rows(group, start, end, timezone.day(now), sources.len(), groups)?;
        }
    } else {
        for (key, aggregate) in groups {
            let key = match key {
                GroupKey::Session(agent, n) => RowKey::Session {
                    agent,
                    session: format!("s{n}"),
                },
                GroupKey::Model((_, provider), (_, model)) => RowKey::Model { provider, model },
                GroupKey::Agent(agent) => RowKey::Agent { agent },
                GroupKey::Day(_) => unreachable!("categorical report"),
            };
            let coverage = if aggregate.partial {
                Coverage::Partial
            } else {
                Coverage::Complete
            };
            let latest = aggregate.latest;
            let mut row = Row::new(key, coverage, aggregate.metrics.unwrap_or_default());
            row.latest = latest;
            report.rows.push(row);
        }
    }
    report.coverage = if report
        .rows
        .iter()
        .all(|row| row.coverage == Coverage::Unavailable)
    {
        Coverage::Unavailable
    } else if report
        .rows
        .iter()
        .all(|row| row.coverage == Coverage::Complete)
        && report
            .sources
            .iter()
            .all(|source| source.coverage == Coverage::Complete)
    {
        Coverage::Complete
    } else {
        Coverage::Partial
    };
    Ok(report)
}

fn combine_coverage(left: Coverage, right: Coverage) -> Coverage {
    if left == Coverage::Complete && right == Coverage::Complete {
        Coverage::Complete
    } else if left == Coverage::Unavailable && right == Coverage::Unavailable {
        Coverage::Unavailable
    } else {
        Coverage::Partial
    }
}

fn calendar_rows(
    group: Group,
    start: NaiveDate,
    end: NaiveDate,
    today: NaiveDate,
    source_count: usize,
    days: BTreeMap<GroupKey, Aggregate>,
) -> Result<Vec<Row>, Overflow> {
    let mut rows = Vec::new();
    let mut days = days.into_iter().peekable();
    let mut from = start;
    while from <= end {
        let to = group.period_end(from).expect("calendar report").min(end);
        let mut complete_days = 0;
        let mut metrics = None;
        let mut agents = BTreeMap::<Agent, (Option<Metrics>, Coverage)>::new();
        while days
            .peek()
            .is_some_and(|(key, _)| *key <= GroupKey::Day(to))
        {
            let (_, day) = days.next().expect("peeked day");
            if let Some(daily_metrics) = day.metrics {
                add(&mut metrics, daily_metrics)?;
                for agent in day.agents {
                    let entry = agents.entry(agent.agent).or_insert((None, agent.coverage));
                    add(&mut entry.0, agent.metrics)?;
                    entry.1 = combine_coverage(entry.1, agent.coverage);
                }
                complete_days += i64::from(!day.partial && day.contributors == source_count);
            }
        }
        let coverage = if metrics.is_none() {
            Coverage::Unavailable
        } else if complete_days == (to - from).num_days() + 1 {
            Coverage::Complete
        } else {
            Coverage::Partial
        };
        let mut row = Row::new(
            RowKey::Calendar {
                from,
                to,
                in_progress: (from..=to).contains(&today),
            },
            coverage,
            metrics.unwrap_or_default(),
        );
        let agents: Vec<_> = agents
            .into_iter()
            .filter_map(|(agent, (metrics, coverage))| {
                metrics.map(|metrics| AgentDay {
                    agent,
                    metrics,
                    coverage,
                })
            })
            .collect();
        if matches!(group, Group::Chart | Group::Overview) {
            row.agents = Some(agents);
        } else if matches!(group, Group::Daily | Group::Weekly | Group::Monthly) {
            row.agent_breakdown = Some(agents);
        }
        rows.push(row);
        let Some(next) = to.succ_opt() else { break };
        from = next;
    }
    Ok(rows)
}
