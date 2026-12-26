use std::{
    collections::BTreeMap,
    env,
    io::{self, IsTerminal, Write},
    os::fd::AsRawFd,
};

use chrono::NaiveDate;
use clap::ValueEnum;
use serde::Serialize;

use crate::{
    report::{Report, Row, RowKey},
    usage::{Agent, Coverage, Metrics},
};

#[derive(Clone, Copy, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Metric {
    Total,
    Input,
    Output,
    Cached,
    Reasoning,
}

impl Metric {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Total => "total",
            Self::Input => "input",
            Self::Output => "output",
            Self::Cached => "cached",
            Self::Reasoning => "reasoning",
        }
    }

    pub(crate) fn value(self, metrics: Metrics) -> Option<u64> {
        match self {
            Self::Total => metrics.total,
            Self::Input => metrics.input,
            Self::Output => metrics.output,
            Self::Cached => metrics.cached_input,
            Self::Reasoning => metrics.reasoning,
        }
    }
}

#[derive(Serialize)]
struct Average {
    numerator: u128,
    denominator: usize,
}

#[derive(Serialize)]
struct Peak {
    day: NaiveDate,
    value: u128,
}

#[derive(Serialize)]
struct Summary {
    total: Option<u128>,
    daily_average: Option<Average>,
    peak_day: Option<Peak>,
    days_with_values: usize,
}

#[derive(Serialize)]
pub struct History {
    #[serde(flatten)]
    pub report: Report,
    metric: Metric,
    summary: Summary,
}

pub fn day_key(row: &Row) -> (NaiveDate, bool) {
    match row.key {
        RowKey::Calendar {
            from, in_progress, ..
        } => (from, in_progress),
        _ => unreachable!("chart with non-calendar row"),
    }
}

impl History {
    pub fn new(mut report: Report, metric: Metric) -> Self {
        let mut summary = Summary {
            total: None,
            daily_average: None,
            peak_day: None,
            days_with_values: 0,
        };
        for row in &mut report.rows {
            let values = row.agents.as_deref().unwrap_or_default();
            let mut known = values
                .iter()
                .filter_map(|source| metric.value(source.metrics));
            let Some(first) = known.next() else {
                row.coverage = Coverage::Unavailable;
                continue;
            };
            let mut agents_with_values = 1;
            // Each chart contains at most 90 days of u64 values per selected agent.
            let value = known.fold(u128::from(first), |sum, value| {
                agents_with_values += 1;
                sum + u128::from(value)
            });
            if agents_with_values < report.sources.len() {
                row.coverage = Coverage::Partial;
            }
            summary.total = Some(summary.total.unwrap_or(0) + value);
            summary.days_with_values += 1;
            if summary
                .peak_day
                .as_ref()
                .is_none_or(|peak| value > peak.value)
            {
                summary.peak_day = Some(Peak {
                    day: day_key(row).0,
                    value,
                });
            }
        }
        summary.daily_average = summary.total.map(|numerator| Average {
            numerator,
            denominator: summary.days_with_values,
        });
        report.coverage = if summary.total.is_none() {
            Coverage::Unavailable
        } else if report
            .rows
            .iter()
            .all(|row| row.coverage == Coverage::Complete)
        {
            Coverage::Complete
        } else {
            Coverage::Partial
        };
        Self {
            report,
            metric,
            summary,
        }
    }

    pub fn print_json(&self, stdout: &io::Stdout) -> io::Result<()> {
        let mut out = stdout.lock();
        serde_json::to_writer(&mut out, self)?;
        writeln!(out)?;
        out.flush()
    }
}

pub struct Bucket {
    pub(crate) from: NaiveDate,
    values: BTreeMap<Agent, u128>,
    complete: bool,
}

impl Bucket {
    pub fn new(rows: &[Row], metric: Metric) -> Self {
        let (from, _) = day_key(&rows[0]);
        let mut bucket = Self {
            from,
            values: BTreeMap::new(),
            complete: true,
        };
        for row in rows {
            bucket.complete &= row.coverage == Coverage::Complete;
            for agent in row.agents.as_deref().unwrap_or_default() {
                if let Some(value) = metric.value(agent.metrics) {
                    *bucket.values.entry(agent.agent).or_default() += u128::from(value);
                }
            }
        }
        bucket
    }

    pub fn total(&self) -> u128 {
        self.values.values().sum()
    }

    pub fn status(&self) -> char {
        if self.values.is_empty() {
            '?'
        } else if !self.complete {
            '~'
        } else if self.total() == 0 {
            '0'
        } else {
            ' '
        }
    }

    /// Filled eighths of the cell above the full cells of a bar.
    #[cfg(test)]
    fn partial(&self, step: u128) -> usize {
        match self.total() % step {
            0 => 0,
            rest => (rest * 8 / step).max(1) as usize,
        }
    }

    #[cfg(test)]
    fn stack(&self, step: u128) -> Vec<Option<Agent>> {
        let total = self.total();
        if total == 0 {
            return Vec::new();
        }
        stack_levels(&self.values, total.div_ceil(step) as usize)
    }

    pub(crate) fn scaled_stack(&self, height: usize, peak: u128) -> (Vec<Option<Agent>>, usize) {
        let total = self.total();
        if total == 0 || peak == 0 || height == 0 {
            return (Vec::new(), 0);
        }
        let units = ((total * (height as u128) * 8 + peak / 2) / peak).max(1);
        let levels = (units.div_ceil(8) as usize).min(height);
        let part = (units - (levels as u128 - 1) * 8) as usize;
        (stacked_levels(&self.values, levels), part)
    }
}

pub(crate) fn stacked_levels(values: &BTreeMap<Agent, u128>, levels: usize) -> Vec<Option<Agent>> {
    let stack = stack_levels(values, levels);
    if levels == 0 || stack.iter().any(Option::is_some) {
        return stack;
    }
    let mut active: Vec<_> = values
        .iter()
        .filter(|&(_, &value)| value > 0)
        .map(|(&agent, &value)| (agent, value))
        .collect();
    if active.is_empty() {
        return stack;
    }
    // A one-cell bar cannot show every agent; color it with the dominant one.
    active.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    active.truncate(levels);
    let top: BTreeMap<_, _> = active.into_iter().collect();
    stack_levels(&top, levels)
}

pub(crate) fn stack_levels(values: &BTreeMap<Agent, u128>, levels: usize) -> Vec<Option<Agent>> {
    let total: u128 = values.values().sum();
    if total == 0 || levels == 0 {
        return Vec::new();
    }
    let active = values.values().filter(|&&value| value > 0).count();
    if levels < active {
        return vec![None; levels];
    }
    let mut stack = Vec::with_capacity(levels);
    let mut running = 0u128;
    let mut assigned = 0usize;
    let mut remaining = active;
    for (&agent, &value) in values.iter().filter(|&(_, &value)| value > 0) {
        running += value;
        remaining -= 1;
        // Keep each positive agent visible if the bar has room for every agent.
        let boundary = ((levels as u128 * running + total / 2) / total) as usize;
        let boundary = boundary.clamp(assigned + 1, levels - remaining);
        stack.extend(std::iter::repeat_n(Some(agent), boundary - assigned));
        assigned = boundary;
    }
    stack
}

#[derive(Clone, Copy)]
pub struct Terminal {
    pub cols: usize,
    pub ascii: bool,
    pub color: bool,
}

impl Terminal {
    pub fn detect(stdout: &io::Stdout, ascii: bool, no_color: bool) -> Self {
        let tty = stdout.is_terminal();
        let dumb = env::var_os("TERM").is_some_and(|term| term == "dumb");
        let mut size = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCGWINSZ writes a winsize to the provided valid pointer.
        if tty && unsafe { libc::ioctl(stdout.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } != 0 {
            size.ws_col = 0;
            size.ws_row = 0;
        }
        let cols = match size.ws_col {
            0 => env::var("COLUMNS")
                .ok()
                .and_then(|v| v.parse::<u16>().ok())
                .map(usize::from)
                .filter(|&v| v > 0)
                .unwrap_or(80),
            value => usize::from(value),
        };
        Self {
            cols,
            ascii: ascii || !tty || dumb,
            color: tty && !dumb && !no_color && env::var_os("NO_COLOR").is_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_stacks_preserve_height_and_use_a_mixed_cell_if_needed() {
        let bucket = Bucket {
            from: NaiveDate::from_ymd_opt(2025, 1, 1).unwrap(),
            complete: true,
            values: BTreeMap::from([(Agent::Codex, 90), (Agent::OpenCode, 10)]),
        };
        assert_eq!(
            bucket.stack(40),
            vec![
                Some(Agent::Codex),
                Some(Agent::Codex),
                Some(Agent::OpenCode)
            ]
        );
        assert_eq!(bucket.stack(100), vec![None]);
        // Two full cells plus half a cell; exact steps have no partial cell.
        assert_eq!(bucket.partial(40), 4);
        assert_eq!(bucket.partial(20), 0);
        // A positive value always shows at least one eighth.
        assert_eq!(bucket.partial(1_000), 1);
    }
}
