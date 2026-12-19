use std::io::{self, Write};

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc};
use serde::Serialize;

use crate::{
    chart::{Bucket, History, Metric, Terminal, day_key},
    remote::RemoteSource,
    render::digits,
    report::{AgentDay, Report, Row, Zone},
    usage::{Agent, Coverage, Metrics},
};

#[derive(Serialize)]
struct Window {
    total: Option<u128>,
    coverage: Coverage,
}

impl Window {
    fn new(rows: &[Row], metric: Metric) -> Self {
        let bucket = Bucket::new(rows, metric);
        let (total, coverage) = match bucket.status() {
            '?' => (None, Coverage::Unavailable),
            '~' => (Some(bucket.total()), Coverage::Partial),
            _ => (Some(bucket.total()), Coverage::Complete),
        };
        Self { total, coverage }
    }
}

#[derive(Serialize)]
struct AgentUsage {
    agent: Agent,
    #[serde(flatten)]
    usage: Window,
    token_breakdown: Breakdown,
    cache_hit_ratio: Option<Ratio>,
}

#[derive(Clone, Copy, Serialize)]
struct Ratio {
    numerator: u128,
    denominator: u128,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Breakdown {
    input: Option<u128>,
    output: Option<u128>,
    cached_input: Option<u128>,
    cache_write: Option<u128>,
    reasoning: Option<u128>,
}

impl Breakdown {
    fn from_days(days: &[&AgentDay]) -> Self {
        let metric =
            |field: fn(Metrics) -> Option<u64>| sum(days.iter().map(|day| field(day.metrics)));
        Self {
            input: metric(|m| m.input),
            output: metric(|m| m.output),
            cached_input: metric(|m| m.cached_input),
            cache_write: metric(|m| m.cache_write),
            reasoning: metric(|m| m.reasoning),
        }
    }

    fn cache_hit_ratio(&self) -> Option<Ratio> {
        self.cached_input
            .zip(self.input)
            .filter(|&(_, input)| input != 0)
            .map(|(numerator, denominator)| Ratio {
                numerator,
                denominator,
            })
    }

    fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.output.is_none()
            && self.cached_input.is_none()
            && self.cache_write.is_none()
            && self.reasoning.is_none()
    }
}

impl AgentUsage {
    fn is_available(&self) -> bool {
        self.usage.total.is_some()
            || !self.token_breakdown.is_empty()
            || self.cache_hit_ratio.is_some()
    }
}

#[derive(Serialize)]
pub struct Overview {
    #[serde(flatten)]
    report: Report,
    #[serde(skip)]
    now: DateTime<Utc>,
    #[serde(skip)]
    days: usize,
    #[serde(skip)]
    metric: Metric,
    #[serde(skip)]
    period: Window,
    today: Window,
    last_7_days: Window,
    last_30_days: Window,
    cache_hit_ratio: Option<Ratio>,
    token_breakdown: Breakdown,
    agents: Vec<AgentUsage>,
}

// The callers sum at most 30 daily values per agent, or a u64 per stored residual.
fn sum(mut values: impl Iterator<Item = Option<u64>>) -> Option<u128> {
    let first = u128::from(values.next()??);
    values.try_fold(first, |sum, value| Some(sum + u128::from(value?)))
}

fn abbreviated(value: Option<u128>) -> String {
    value.map_or_else(|| "n/a".into(), |value| compact(value, usize::MAX))
}

fn compact(value: u128, width: usize) -> String {
    for (unit, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")] {
        if value < unit {
            continue;
        }
        for scale in [100, 10, 1] {
            let rounded = (value * scale + unit / 2) / unit;
            if rounded >= 1000 * scale && suffix != "B" {
                return if suffix == "K" {
                    "1M".into()
                } else {
                    "1B".into()
                };
            }
            let mut number = digits(rounded / scale);
            if !rounded.is_multiple_of(scale) {
                let decimals = format!("{:02}", rounded % scale * (100 / scale));
                number.push('.');
                number.push_str(decimals.trim_end_matches('0'));
            }
            number.push_str(suffix);
            if number.len() <= width || scale == 1 {
                return number;
            }
        }
    }
    value.to_string()
}

fn agent_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Codex => "Codex",
        Agent::OpenCode => "OpenCode",
        Agent::ClaudeCode => "Claude Code",
    }
}

impl Overview {
    pub fn new(report: Report, now: DateTime<Utc>, days: usize, metric: Metric) -> Self {
        let report = History::new(report, metric).report;
        let total_rows = report.rows.len();
        let period_len = days.min(total_rows).max(1);
        let period = &report.rows[total_rows.saturating_sub(period_len)..];
        let week = &report.rows[total_rows.saturating_sub(7.min(total_rows))..];
        let month = &report.rows[total_rows.saturating_sub(30.min(total_rows))..];
        let period_days: Vec<_> = period
            .iter()
            .flat_map(|row| row.agents.iter().flatten())
            .collect();
        let token_breakdown = Breakdown::from_days(&period_days);
        let cache_hit_ratio = token_breakdown.cache_hit_ratio();
        let agents = report
            .sources
            .iter()
            .map(|source| {
                let source_days: Vec<_> = period_days
                    .iter()
                    .copied()
                    .filter(|day| day.agent == source.agent)
                    .collect();
                let token_breakdown = Breakdown::from_days(&source_days);
                let cache_hit_ratio = token_breakdown.cache_hit_ratio();
                let (count, total) = source_days
                    .iter()
                    .filter_map(|day| metric.value(day.metrics))
                    .fold((0, 0), |(count, total), value| {
                        (count + 1, total + u128::from(value))
                    });
                let coverage = if count == 0 {
                    Coverage::Unavailable
                } else if count == period.len() && source.coverage == Coverage::Complete {
                    Coverage::Complete
                } else {
                    Coverage::Partial
                };
                AgentUsage {
                    agent: source.agent,
                    usage: Window {
                        total: (count > 0).then_some(total),
                        coverage,
                    },
                    token_breakdown,
                    cache_hit_ratio,
                }
            })
            .collect();

        Self {
            now,
            days,
            metric,
            period: Window::new(period, metric),
            today: Window::new(&report.rows[total_rows - 1..], metric),
            last_7_days: Window::new(week, metric),
            last_30_days: Window::new(month, metric),
            cache_hit_ratio,
            token_breakdown,
            agents,
            report,
        }
    }

    fn period_rows(&self) -> &[Row] {
        let rows = &self.report.rows;
        let start = rows.len().saturating_sub(self.days);
        &rows[start..]
    }

    pub fn coverage(&self) -> Coverage {
        self.report.coverage
    }

    pub fn print(
        &self,
        json: bool,
        ascii: bool,
        no_color: bool,
        verbose: bool,
        stdout: &io::Stdout,
    ) -> io::Result<()> {
        let mut out = stdout.lock();
        if json {
            serde_json::to_writer(&mut out, self)?;
            writeln!(out)?;
        } else {
            self.draw(Terminal::detect(stdout, ascii, no_color), verbose, &mut out)?;
        }
        out.flush()
    }

    fn draw(&self, mut term: Terminal, verbose: bool, mut out: impl Write) -> io::Result<()> {
        let margin = if term.cols > 80 {
            2
        } else {
            match term.cols {
                76..=80 => (term.cols - 76) / 2,
                52.. => 2,
                _ => 0,
            }
        };
        term.cols -= margin * 2;
        let period = self.period_rows();
        let (from, _) = day_key(&period[0]);
        let (to, open) = day_key(&period[period.len() - 1]);
        let start = if from.year() != to.year() {
            "%d %b %Y"
        } else if from.month() != to.month() {
            "%d %b"
        } else {
            "%d"
        };
        let dates = format!(
            "{}{}{}  {}  {}",
            from.format(start),
            if term.ascii { "-" } else { "–" },
            to.format("%d %b %Y"),
            if term.ascii { "|" } else { "·" },
            timezone_label(self.report.timezone, to, self.now),
        );
        let mut header = Line::default();
        if term.cols >= 23 {
            header.push(ACCENT, if term.ascii { "-=#" } else { "▂▅▇" });
            header.push("", "  ");
        }
        header.push("1;38;2;255;255;255", "AgentUsage");
        header.push(MUTED, concat!(" v", env!("CARGO_PKG_VERSION")));
        if header.width() + 2 + display_width(&dates) <= term.cols {
            header.pad(term.cols - display_width(&dates));
            header.push(MUTED, dates);
            header.print(term, margin, &mut out)?;
        } else {
            header.print(term, margin, &mut out)?;
            Line::new(MUTED, dates).print(term, margin, &mut out)?;
        }
        writeln!(out)?;

        let mut headline = Line::new(ACCENT, abbreviated(self.period.total));
        headline.partial(self.period.coverage);
        headline.push(
            BOLD,
            if self.metric == Metric::Total {
                " tokens".to_owned()
            } else {
                format!(" {} tokens", self.metric.name())
            },
        );
        let suffix = format!("  /  last {} days", self.days);
        let short_suffix = format!(" / {} days", self.days);
        headline.push(
            MUTED,
            if headline.width() + display_width(&suffix) <= term.cols {
                suffix.as_str()
            } else {
                short_suffix.as_str()
            },
        );
        let mut side = self.sidebar(term, open);
        let two_column = term.cols >= 76 && side.iter().all(|l| l.width() <= 25);
        // Keep the approved 48-cell chart at 80 columns, then use wider terminals for the chart.
        let chart_width = if two_column {
            term.cols.saturating_sub(28)
        } else {
            term.cols.min(48)
        };
        let split = chart_width + 3;
        let chart = activity(period, chart_width, term, self.metric);
        let shares = self.agent_bars(term, chart_width);
        let mut lines = vec![headline];
        if two_column {
            lines.push(Line::default());
            lines.extend(chart);
            while lines.len() < 12 {
                lines.push(Line::default());
            }
            lines.extend(shares);
            let mut right = side.into_iter().peekable();
            let mut combined = Vec::new();
            for mut left in lines {
                if let Some(pending) = right.peek() {
                    if pending.0.is_empty() {
                        right.next();
                    } else if left.width() <= chart_width {
                        let pending = right.next().expect("peeked right line");
                        left.pad(split);
                        left.0.extend(pending.0);
                    }
                }
                combined.push(left);
            }
            for pending in right {
                let mut line = Line::default();
                if !pending.0.is_empty() {
                    line.pad(split);
                    line.0.extend(pending.0);
                }
                combined.push(line);
            }
            lines = combined;
        } else {
            lines.extend(side.drain(..2));
            lines.push(Line::default());
            lines.extend(chart);
            lines.push(Line::default());
            lines.extend(shares);
            lines.push(Line::default());
            let mut rest: Vec<_> = side.into_iter().collect();
            while rest.first().is_some_and(|line| line.0.is_empty()) {
                rest.remove(0);
            }
            while rest.last().is_some_and(|line| line.0.is_empty()) {
                rest.pop();
            }
            lines.extend(rest);
        }
        for row in lines {
            row.print(term, margin, &mut out)?;
        }
        self.quota_section(term, margin, &mut out)?;
        if verbose {
            self.coverage_details(term, margin, &mut out)?;
        } else {
            self.coverage_summary(term, margin, &mut out)?;
        }
        if let Some(note) = self.report.calendar_note() {
            writeln!(out)?;
            Line::new(MUTED, note).print(term, margin, &mut out)?;
        }
        Ok(())
    }

    fn sidebar(&self, term: Terminal, open: bool) -> Vec<Line> {
        let width = term.cols.saturating_sub(2).min(23);
        let (branch, end) = if term.ascii {
            ("+-", "+-")
        } else {
            ("├─", "╰─")
        };
        let mut today = Line::new(MUTED, if open { "Today so far" } else { "End day" });
        today.value(width, ACCENT, abbreviated(self.today.total));
        today.partial(self.today.coverage);
        let mut month = Line::new(MUTED, "Last 30 days");
        month.value(width, BOLD, abbreviated(self.last_30_days.total));
        month.partial(self.last_30_days.coverage);
        let sections: Vec<_> = self
            .agents
            .iter()
            .filter(|agent| agent.is_available())
            .collect();
        let mut lines = vec![today, month];
        if sections.is_empty() {
            return lines;
        }
        let mut title = Line::new(BOLD, "Breakdown");
        title.push(MUTED, format!("  /  {} days", self.days));
        title.partial(self.period.coverage);
        lines.push(title);
        for (index, agent) in sections.into_iter().enumerate() {
            if index > 0 {
                lines.push(Line::default());
            }
            let (glyph, _, bold) = agent_visual(term, agent.agent);
            let mut header = Line::new(bold, format!("{glyph} {}", agent_name(agent.agent)));
            if let Some(total) = agent.usage.total {
                header.value(width, BOLD, compact(total, usize::MAX));
            }
            header.partial(agent.usage.coverage);
            lines.push(header);
            let b = &agent.token_breakdown;
            let children: Vec<_> = [("Cached", b.cached_input), ("Cache write", b.cache_write)]
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value)))
                .collect();
            if let Some(value) = b.input {
                lines.push(metric_line(width, None, "Input", value, BOLD));
                let count = children.len();
                for (child_index, (name, value)) in children.into_iter().enumerate() {
                    let prefix = if child_index + 1 == count {
                        end
                    } else {
                        branch
                    };
                    lines.push(metric_line(width, Some(prefix), name, value, INK));
                }
            } else {
                for (name, value) in children {
                    lines.push(metric_line(width, None, name, value, INK));
                }
            }
            if let Some(value) = b.output {
                lines.push(metric_line(width, None, "Output", value, BOLD));
                if let Some(value) = b.reasoning {
                    lines.push(metric_line(width, Some(end), "Reasoning", value, INK));
                }
            } else if let Some(value) = b.reasoning {
                lines.push(metric_line(width, None, "Reasoning", value, INK));
            }
            if let Some(ratio) = agent.cache_hit_ratio {
                let mut hit = Line::new(INK, "  Cache hit");
                hit.value(width, ACCENT, percent(ratio.numerator, ratio.denominator));
                hit.partial(agent.usage.coverage);
                lines.push(hit);
            }
        }
        lines
    }

    fn agent_bars(&self, term: Terminal, width: usize) -> Vec<Line> {
        let total = self.period.total.unwrap_or(0);
        let mut bar = Line::default();
        let legend_width = width;
        let mut legend = Line::default();
        let mut lines = Vec::new();
        let mut running = 0;
        let mut remaining = self
            .agents
            .iter()
            .filter(|a| a.usage.total > Some(0))
            .count();
        for agent in &self.agents {
            let Some(used) = agent.usage.total else {
                continue;
            };
            let (glyph, color, bold) = agent_visual(term, agent.agent);
            if used > 0 {
                running += used;
                remaining -= 1;
                // Round cumulative boundaries and reserve one cell per positive contribution.
                let end = ((running * width as u128 + total / 2) / total) as usize;
                if width >= self.agents.len() {
                    let start = bar.width();
                    let end = end.clamp(start + 1, width - remaining);
                    bar.push(color, glyph.repeat(end - start));
                }
            }
            let mut label = Line::new(bold, format!("{glyph} {}", agent_name(agent.agent)));
            label.push(INK, format!("  {}", compact(used, usize::MAX)));
            label.partial(agent.usage.coverage);
            if total > 0 {
                label.push(MUTED, format!("  {}", percent(used, total)));
            }
            if legend.width() > 0 {
                if legend.width() + 3 + label.width() > legend_width {
                    lines.push(std::mem::take(&mut legend));
                } else {
                    legend.push("", "   ");
                }
            }
            legend.0.extend(label.0);
        }
        lines.push(legend);
        if bar.width() > 0 {
            lines.insert(0, bar);
        }
        lines
    }

    fn quota_section(&self, term: Terminal, margin: usize, mut out: impl Write) -> io::Result<()> {
        writeln!(out)?;
        let Some(remote) = &self.report.remote else {
            let sep = if term.ascii { " | " } else { " · " };
            Line::new(MUTED, "Subscription quota").print(term, margin, &mut out)?;
            Line::new(MUTED, format!("unavailable{sep}local mode"))
                .print(term, margin, &mut out)?;
            return Ok(());
        };
        if remote.sources.is_empty() {
            Line::new(MUTED, "Subscription quota  unavailable").print(term, margin, &mut out)?;
            return Ok(());
        }
        Line::new(BOLD, "Subscription quota").print(term, margin, &mut out)?;
        let bar_width = if term.cols >= 64 {
            12
        } else if term.cols >= 42 {
            8
        } else {
            4
        };
        for source in &remote.sources {
            self.quota_source(term, margin, source, bar_width, &mut out)?;
            if source.agent == Agent::OpenCode && source.reasons.contains("usage_key_missing") {
                Line::new(
                    MUTED,
                    "  Enable global OpenCode usage: agentusage setup opencode",
                )
                .print(term, margin, &mut out)?;
            }
        }
        Ok(())
    }

    fn quota_source(
        &self,
        term: Terminal,
        margin: usize,
        source: &RemoteSource,
        bar_width: usize,
        mut out: impl Write,
    ) -> io::Result<()> {
        let sep = if term.ascii { " | " } else { " · " };
        let mut header = Line::default();
        header.push(BOLD, format!("  {}", provider_name(source.agent)));
        if source.fallback {
            header.push(MUTED, "  local fallback");
            if source.quota.is_empty() {
                header.push(AMBER, format!("{sep}quota unavailable"));
            } else {
                header.push(MUTED, format!("{sep}quota remote"));
            }
        } else {
            header.push(MUTED, format!("  remote{sep}{}", source.remote_scope));
            if source.quota.is_empty() {
                header.push(AMBER, format!("{sep}quota unavailable"));
            } else if source.quota_coverage != Coverage::Complete {
                header.push(AMBER, format!("{sep}quota partial"));
            }
        }
        header.print(term, margin, &mut out)?;
        if source.quota.is_empty() {
            return Ok(());
        }
        for meter in source.quota.iter().take(6) {
            let mut line = Line::default();
            line.push(MUTED, format!("    {:<8}", meter.label));
            let remaining = meter
                .remaining_percent
                .or_else(|| meter.used_percent.map(|used| 100.0 - used));
            match remaining {
                Some(percent) if percent.is_finite() => {
                    let percent = percent.clamp(0.0, 100.0);
                    let filled = ((percent / 100.0) * bar_width as f64).round() as usize;
                    let filled = filled.min(bar_width);
                    let full = if term.ascii { '#' } else { '█' };
                    let empty = if term.ascii { '-' } else { '░' };
                    line.push(MUTED, "[");
                    line.push(ACCENT, full.to_string().repeat(filled));
                    line.push(
                        MUTED,
                        format!("{}] ", empty.to_string().repeat(bar_width - filled)),
                    );
                    line.push(INK, format!("{}% left", percent_text(percent)));
                }
                _ => {
                    line.push(MUTED, "[");
                    line.push(
                        MUTED,
                        (if term.ascii { '-' } else { '░' })
                            .to_string()
                            .repeat(bar_width),
                    );
                    line.push(MUTED, "] n/a left");
                }
            }
            line.push(
                MUTED,
                format!("  resets {}", reset_countdown(meter.resets_at, self.now)),
            );
            if let Some(status) = meter.status.as_deref()
                && status != "ok"
            {
                line.push(AMBER, format!("{sep}{status}"));
            }
            line.print(term, margin, &mut out)?;
        }
        Ok(())
    }

    fn coverage_summary(
        &self,
        term: Terminal,
        margin: usize,
        mut out: impl Write,
    ) -> io::Result<()> {
        let coverage = self.coverage();
        if coverage == Coverage::Complete {
            return Ok(());
        }
        writeln!(out)?;
        let sep = if term.ascii { "|" } else { "·" };
        let mut line = Line::new(
            AMBER,
            match coverage {
                Coverage::Complete => unreachable!(),
                Coverage::Partial => "~ Partial coverage",
                Coverage::Unavailable => "? Coverage unavailable",
            },
        );
        let missing = self
            .report
            .rows
            .iter()
            .filter(|row| row.coverage == Coverage::Unavailable)
            .count();
        if missing > 0 {
            line.push(
                MUTED,
                format!(
                    "  {sep}  {missing} of {} days unavailable",
                    self.report.rows.len()
                ),
            );
        }
        if self.period.coverage == Coverage::Partial {
            line.push(MUTED, format!("  {sep}  shares use known totals"));
        }
        line.print(term, margin, &mut out)
    }

    fn coverage_details(
        &self,
        term: Terminal,
        margin: usize,
        mut out: impl Write,
    ) -> io::Result<()> {
        self.coverage_summary(term, margin, &mut out)?;
        if self.report.remote.is_none()
            && self.report.sources.iter().all(|s| s.reasons.is_empty())
            && self.report.unattributed.is_empty()
        {
            return Ok(());
        }
        if !self.report.unattributed.is_empty() {
            writeln!(
                out,
                "{}Unattributed usage (whole scan, excluded from grouped totals)",
                " ".repeat(margin)
            )?;
            for item in &self.report.unattributed {
                let mut line = Line::new(MUTED, format!("  {} ", item.agent.name()));
                line.push(
                    INK,
                    format!("{} tokens", abbreviated(item.metrics.total.map(u128::from))),
                );
                line.print(term, margin, &mut out)?;
            }
        }
        for source in &self.report.sources {
            let notes: Vec<_> = source
                .reasons
                .iter()
                .filter_map(|&reason| match reason {
                    "session_residual" => None,
                    "counter_mismatch" => Some("counters do not reconcile"),
                    "identity_conflict" => Some("conflicting record identities"),
                    "incomplete_record" => Some("incomplete records"),
                    "invalid_record" => Some("invalid records"),
                    "invalid_label" => Some("invalid metadata labels"),
                    "missing_identity" => Some("missing record identity"),
                    "missing_time" => Some("missing or invalid timestamps"),
                    "read_error" => Some("some records could not be read"),
                    "no_records" => Some("no readable usage records"),
                    "unsafe_sqlite" => Some("a safe SQLite snapshot was unavailable"),
                    "unsupported_schema" => Some("unrecognized record format"),
                    "unsupported_source" => Some("source format unavailable"),
                    "remote_unsupported_dimension" => Some("remote dimension unavailable"),
                    "remote_unsupported_range" => Some("remote history range unavailable"),
                    "remote_unavailable" => Some("remote service unavailable"),
                    "remote_timeout" => Some("remote request timed out"),
                    "remote_malformed" => Some("remote response was invalid"),
                    "remote_partial" => Some("remote fields were incomplete"),
                    "remote_unsupported" => Some("remote endpoint unsupported"),
                    "auth_failed" => Some("authentication failed"),
                    "missing_credentials" => Some("remote credentials are missing"),
                    "invalid_credentials" => Some("remote credentials were rejected"),
                    "credential_storage_error" => Some("stored credentials could not be read"),
                    "local_fallback" => Some("local fallback used"),
                    _ => Some("some records could not be verified"),
                })
                .collect();
            if !notes.is_empty() {
                Line::new(
                    MUTED,
                    format!("{}: {}.", agent_name(source.agent), notes.join(", ")),
                )
                .print(term, margin, &mut out)?;
            }
            let mut residuals = self
                .report
                .unattributed
                .iter()
                .filter(|item| item.agent == source.agent)
                .map(|item| item.metrics.total)
                .peekable();
            if residuals.peek().is_some() {
                Line::new(
                    MUTED,
                    format!(
                        "{}: {} unattributed tokens across the scan (excluded from daily totals).",
                        agent_name(source.agent),
                        abbreviated(sum(residuals))
                    ),
                )
                .print(term, margin, &mut out)?;
            }
        }
        if let Some(remote) = &self.report.remote {
            for source in &remote.sources {
                if source.reasons.is_empty() {
                    continue;
                }
                let reasons: Vec<_> = source.reasons.iter().copied().collect();
                Line::new(
                    MUTED,
                    format!(
                        "{} remote: {}.",
                        provider_name(source.agent),
                        reasons.join(", ")
                    ),
                )
                .print(term, margin, &mut out)?;
            }
        }
        Ok(())
    }
}

fn agent_visual(term: Terminal, agent: Agent) -> (&'static str, &'static str, &'static str) {
    match agent {
        Agent::Codex => (if term.ascii { "#" } else { "█" }, MINT, ACCENT),
        Agent::OpenCode => (
            if term.ascii {
                "+"
            } else if term.color {
                "█"
            } else {
                "■"
            },
            LAVENDER,
            "1;38;2;186;166;255",
        ),
        Agent::ClaudeCode => (
            if term.ascii { ":" } else { "▪" },
            BLUE,
            "1;38;2;135;196;255",
        ),
    }
}

fn metric_line(
    width: usize,
    prefix: Option<&str>,
    name: &str,
    value: u128,
    style: &'static str,
) -> Line {
    let mut line = Line::default();
    if let Some(prefix) = prefix {
        line.push(RULE, format!("  {prefix} "));
        line.push(MUTED, name);
    } else {
        line.push(INK, format!("  {name}"));
    }
    line.value(width, style, compact(value, usize::MAX));
    line
}

fn timezone_label(timezone: Zone, day: NaiveDate, now: DateTime<Utc>) -> String {
    match timezone {
        Zone::Utc => "UTC".into(),
        Zone::Local => {
            let offset = day
                .and_hms_opt(12, 0, 0)
                .and_then(|local| Local.from_local_datetime(&local).earliest())
                .map_or_else(
                    || now.with_timezone(&Local).offset().local_minus_utc(),
                    |datetime| datetime.offset().local_minus_utc(),
                );
            let sign = if offset < 0 { '-' } else { '+' };
            let offset = offset.unsigned_abs();
            format!("UTC{sign}{:02}:{:02}", offset / 3600, (offset % 3600) / 60)
        }
    }
}

fn provider_name(agent: Agent) -> &'static str {
    match agent {
        Agent::Codex => "Codex",
        Agent::OpenCode => "OpenCode Go",
        Agent::ClaudeCode => "Claude Code",
    }
}

fn percent_text(value: f64) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{:.0}", value.round())
    } else {
        format!("{value:.1}")
    }
}

fn reset_countdown(resets_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(reset) = resets_at else {
        return "unknown".into();
    };
    let seconds = (reset - now).num_seconds();
    if seconds <= 0 {
        return "now".into();
    }
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m")
    } else {
        format!("{seconds}s")
    }
}

const INK: &str = "38;2;237;243;255";
const BOLD: &str = "1;38;2;237;243;255";
const MUTED: &str = "38;2;173;188;208";
const RULE: &str = "38;2;113;132;157";
const BLUE: &str = "38;2;135;196;255";
const MINT: &str = "38;2;93;231;202";
const ACCENT: &str = "1;38;2;93;231;202";
const LAVENDER: &str = "38;2;186;166;255";
const AMBER: &str = "38;2;255;202;120";

fn char_width(c: char) -> usize {
    match c {
        '\0'..='\u{1f}' | '\u{7f}'..='\u{9f}' => 0,
        '\u{0300}'..='\u{036f}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{200b}'..='\u{200f}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{fe00}'..='\u{fe0f}'
        | '\u{fe20}'..='\u{fe2f}'
        | '\u{feff}' => 0,
        '\u{1100}'..='\u{115f}'
        | '\u{231a}'..='\u{231b}'
        | '\u{2329}'..='\u{232a}'
        | '\u{23e9}'..='\u{23ec}'
        | '\u{23f0}'
        | '\u{23f3}'
        | '\u{25fd}'..='\u{25fe}'
        | '\u{2614}'..='\u{2615}'
        | '\u{2648}'..='\u{2653}'
        | '\u{267f}'
        | '\u{2693}'
        | '\u{26a1}'
        | '\u{26aa}'..='\u{26ab}'
        | '\u{26bd}'..='\u{26be}'
        | '\u{26c4}'..='\u{26c5}'
        | '\u{26ce}'
        | '\u{26d4}'
        | '\u{26ea}'
        | '\u{26f2}'..='\u{26f3}'
        | '\u{26f5}'
        | '\u{26fa}'
        | '\u{26fd}'
        | '\u{2705}'
        | '\u{270a}'..='\u{270b}'
        | '\u{2728}'
        | '\u{274c}'
        | '\u{274e}'
        | '\u{2753}'..='\u{2755}'
        | '\u{2757}'
        | '\u{2795}'..='\u{2797}'
        | '\u{27b0}'
        | '\u{27bf}'
        | '\u{2b1b}'..='\u{2b1c}'
        | '\u{2b50}'
        | '\u{2b55}'
        | '\u{2e80}'..='\u{2e99}'
        | '\u{2e9b}'..='\u{2ef3}'
        | '\u{2f00}'..='\u{2fd5}'
        | '\u{2ff0}'..='\u{2fff}'
        | '\u{3000}'..='\u{303e}'
        | '\u{3041}'..='\u{3096}'
        | '\u{3099}'..='\u{30ff}'
        | '\u{3105}'..='\u{312f}'
        | '\u{3131}'..='\u{318e}'
        | '\u{3190}'..='\u{31e3}'
        | '\u{31f0}'..='\u{321e}'
        | '\u{3220}'..='\u{3247}'
        | '\u{3250}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{a48c}'
        | '\u{a490}'..='\u{a4c6}'
        | '\u{a960}'..='\u{a97c}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe10}'..='\u{fe19}'
        | '\u{fe30}'..='\u{fe52}'
        | '\u{fe54}'..='\u{fe66}'
        | '\u{fe68}'..='\u{fe6b}'
        | '\u{ff01}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1f64f}'
        | '\u{1f900}'..='\u{1f9ff}'
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 1,
    }
}

fn display_width(text: &str) -> usize {
    let mut width = 0;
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
        width += char_width(c);
    }
    width
}

// Keep ANSI out of column measurements and account for display cell widths.
#[derive(Default)]
struct Line(Vec<(&'static str, String)>);

impl Line {
    fn new(style: &'static str, text: impl Into<String>) -> Self {
        Self(vec![(style, text.into())])
    }

    fn width(&self) -> usize {
        self.0.iter().map(|(_, text)| display_width(text)).sum()
    }

    fn push(&mut self, style: &'static str, text: impl Into<String>) {
        self.0.push((style, text.into()));
    }

    fn pad(&mut self, column: usize) {
        self.push("", " ".repeat(column.saturating_sub(self.width())));
    }

    fn value(&mut self, width: usize, style: &'static str, value: String) {
        self.pad(
            width
                .saturating_sub(display_width(&value))
                .max(self.width() + 1),
        );
        self.push(style, value);
    }

    fn partial(&mut self, coverage: Coverage) {
        if coverage == Coverage::Partial {
            self.push(AMBER, " ~");
        }
    }

    fn print(self, term: Terminal, margin: usize, mut out: impl Write) -> io::Result<()> {
        if self.width() > term.cols {
            let text: String = self.0.into_iter().map(|(_, s)| s).collect();
            let mut row = String::new();
            let mut row_width = 0;
            for word in text.split_whitespace() {
                let word_width = display_width(word);
                if row_width > 0 && row_width + 1 + word_width > term.cols {
                    writeln!(out, "{:margin$}{row}", "")?;
                    row.clear();
                    row_width = 0;
                }
                if row_width > 0 {
                    row.push(' ');
                    row_width += 1;
                }
                for c in word.chars() {
                    let width = char_width(c);
                    if row_width + width > term.cols && row_width > 0 {
                        writeln!(out, "{:margin$}{row}", "")?;
                        row.clear();
                        row_width = 0;
                    }
                    row.push(c);
                    row_width += width;
                }
            }
            return writeln!(out, "{:margin$}{row}", "");
        }
        if !self.0.is_empty() {
            write!(out, "{:margin$}", "")?;
        }
        for (style, text) in self.0 {
            if term.color && !style.is_empty() {
                write!(out, "\x1b[{style}m{text}\x1b[0m")?;
            } else {
                write!(out, "{text}")?;
            }
        }
        writeln!(out)
    }
}

fn percent(value: u128, total: u128) -> String {
    let tenths = (value * 1000 + total / 2) / total;
    format!("{}.{:01}%", tenths / 10, tenths % 10)
}

fn activity(rows: &[Row], width: usize, term: Terminal, metric: Metric) -> Vec<Line> {
    let axis = if width < 41 { 4 } else { 5 };
    let available = width.saturating_sub(axis + 1).max(1);
    let start = axis + 2;
    if rows.len() <= 7 {
        let daily: Vec<_> = rows
            .iter()
            .map(|row| Bucket::new(std::slice::from_ref(row), metric))
            .collect();
        let peak = daily.iter().map(Bucket::total).max().unwrap_or(0);
        let slot = (available / daily.len().max(1)).max(1);
        let labels: Vec<_> = daily
            .iter()
            .map(|day| bucket_label(day, slot.saturating_sub(1)))
            .collect();
        if peak == 0 || slot < 4 || labels.iter().any(|value| value.len() >= slot) {
            return rows
                .iter()
                .zip(&daily)
                .map(|(row, day)| {
                    let mut line = Line::new(MUTED, day_key(row).0.format("%a").to_string());
                    line.value(width.min(23), INK, bucket_label(day, usize::MAX));
                    line
                })
                .collect();
        }
    }
    let (buckets, slot): (Vec<_>, usize) = if rows.len() <= 7 {
        let daily: Vec<_> = rows
            .iter()
            .map(|row| Bucket::new(std::slice::from_ref(row), metric))
            .collect();
        let slot = (available / daily.len().max(1)).max(1);
        (daily, slot)
    } else {
        let columns = (available / 4).max(1);
        let span = rows.len().div_ceil(columns).max(1);
        let buckets: Vec<_> = rows
            .chunks(span)
            .map(|rows| Bucket::new(rows, metric))
            .collect();
        let slot = (available / buckets.len().max(1)).max(1);
        (buckets, slot)
    };
    let peak = buckets.iter().map(Bucket::total).max().unwrap_or(0);
    let bar = (slot / 2).clamp(1, 5);
    let used = slot * buckets.len();
    let plot_start = start + available.saturating_sub(used) / 2;
    let label_width: usize = if rows.len() <= 7 { 4 } else { 7 };

    let mut lines = Vec::new();
    let glyphs = if term.ascii {
        ["", "_", "_", "=", "=", "=", "#", "#", "#"]
    } else {
        ["", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"]
    };
    let stacks: Vec<_> = buckets
        .iter()
        .map(|bucket| bucket.scaled_stack(6, peak))
        .collect();
    for level in (1..=6).rev() {
        let mut row = Line::default();
        if level == 6 || (level % 2 == 0 && peak >= 6) {
            let tick = compact((peak * level as u128 + 3) / 6, axis);
            row.push(MUTED, format!("{tick:>axis$}"));
        }
        row.pad(axis);
        row.push(RULE, if term.ascii { " |" } else { " │" });
        for (i, (bucket, (stack, top_part))) in buckets.iter().zip(&stacks).enumerate() {
            let total = bucket.total();
            if total == 0 {
                continue;
            }
            let level_count = stack.len();
            if level > level_count {
                continue;
            }
            let part = if level == level_count { *top_part } else { 8 };
            let agent = stack.get(level - 1).copied().flatten();
            let glyph = if agent.is_none() {
                if term.ascii { "*" } else { "▒" }
            } else if part < 8 && !term.ascii {
                glyphs[part]
            } else if term.ascii {
                if part >= 6 {
                    "#"
                } else if part >= 3 {
                    "="
                } else {
                    "_"
                }
            } else {
                "█"
            };
            let style = match agent {
                Some(Agent::Codex) => MINT,
                Some(Agent::OpenCode) => LAVENDER,
                Some(Agent::ClaudeCode) => BLUE,
                None => RULE,
            };
            row.pad(plot_start + i * slot + (slot - bar) / 2);
            row.push(style, glyph.repeat(bar));
        }
        lines.push(row);
    }
    let (corner, rule) = if term.ascii {
        ("+", "-")
    } else {
        ("└", "─")
    };
    let mut baseline = Line::new(MUTED, format!("{:>axis$} ", 0));
    baseline.push(
        RULE,
        format!("{corner}{}", rule.repeat(available.saturating_sub(1))),
    );
    lines.push(baseline);

    let label_every = label_width.div_ceil(slot).max(1);
    let date_format = if rows.len() <= 7 { "%a" } else { "%b %d" };
    let mut dates = Line::default();
    let mut values = Line::default();
    let show_values = slot >= 5;
    let mut statuses = Line::default();
    for (i, bucket) in buckets.iter().enumerate() {
        let column = plot_start + i * slot;
        if i.is_multiple_of(label_every) {
            let day = bucket.from.format(date_format).to_string();
            let offset = slot.saturating_sub(day.len()) / 2;
            dates.pad(column + offset);
            dates.push(
                if i + 1 == buckets.len() {
                    ACCENT
                } else {
                    MUTED
                },
                day,
            );
        }
        if show_values {
            let value = bucket_label(bucket, slot.saturating_sub(1));
            let offset = slot.saturating_sub(1 + value.len()) / 2;
            values.pad(column + offset);
            let style = match bucket.status() {
                '?' | '~' => AMBER,
                _ if i + 1 == buckets.len() => ACCENT,
                _ => INK,
            };
            values.push(style, value);
        } else if i == 0 || bucket.status() != ' ' {
            statuses.pad(column + slot / 2);
            let style = match bucket.status() {
                '?' | '~' => AMBER,
                '0' => MUTED,
                _ => INK,
            };
            statuses.push(style, bucket.status().to_string());
        }
    }
    if show_values {
        lines.extend([dates, values]);
    } else {
        if !statuses.0.is_empty() {
            lines.push(statuses);
        }
        if !dates.0.is_empty() {
            lines.push(dates);
        }
    }
    lines
}

fn bucket_label(bucket: &Bucket, max_len: usize) -> String {
    match bucket.status() {
        '?' => "?".into(),
        '~' => format!("{}~", compact(bucket.total(), max_len.saturating_sub(1))),
        _ => compact(bucket.total(), max_len),
    }
}

#[cfg(test)]
mod tests {
    use super::{Line, display_width};

    #[test]
    fn display_width_ignores_ansi_and_counts_unicode_cells() {
        assert_eq!(display_width("\x1b[38;2;1;2;3mTok\x1b[0m"), 3);
        assert_eq!(display_width("界"), 2);
        assert_eq!(display_width("e\u{301}"), 1);
        assert_eq!(display_width("■ ▪ ·"), 5);
    }

    #[test]
    fn line_wrapping_respects_display_width() {
        let line = Line::new("", "界界界");
        let mut out = Vec::new();
        let term = crate::chart::Terminal {
            cols: 4,
            ascii: true,
            color: false,
        };
        line.print(term, 0, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text, "界界\n界\n");
    }
}
