use std::io::{self, Write};

use crate::{
    remote::format_micro_cents_u128,
    report::{Report, RowKey},
    usage::Coverage,
};

pub fn coverage_name(coverage: Coverage) -> &'static str {
    match coverage {
        Coverage::Complete => "complete",
        Coverage::Partial => "partial",
        Coverage::Unavailable => "unavailable",
    }
}

fn number(value: Option<u64>) -> String {
    value.map_or_else(|| "-".into(), |value| digits(u128::from(value)))
}

pub fn digits(value: u128) -> String {
    let digits = value.to_string();
    let mut result = String::new();
    for (i, digit) in digits.bytes().enumerate() {
        if i != 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(char::from(digit));
    }
    result
}

fn table(report: &Report, mut out: impl Write) -> io::Result<()> {
    let headers = [
        "Group",
        "Input",
        "Output",
        "Cached input",
        "Cache write",
        "Reasoning",
        "Cache hit",
        "Total",
        "Coverage",
    ];
    let mut widths = headers.map(str::len);
    let mut rows = Vec::new();
    for row in &report.rows {
        let (key, open) = match &row.key {
            RowKey::Calendar {
                from,
                to,
                in_progress,
            } => (
                if from == to {
                    from.to_string()
                } else {
                    format!("{from} to {to}")
                },
                *in_progress,
            ),
            RowKey::Session { agent, session } => (format!("{} {session}", agent.name()), false),
            RowKey::Model { provider, model } => (
                format!(
                    "{} / {}",
                    provider.as_deref().unwrap_or("(unknown)"),
                    model.as_deref().unwrap_or("(unknown)")
                ),
                false,
            ),
            RowKey::Agent { agent } => (agent.name().to_owned(), false),
        };
        let metrics = row.metrics;
        let hit = row.cache_hit_ratio.as_ref().map_or_else(
            || "-".into(),
            |ratio| {
                let denominator = u128::from(ratio.denominator);
                let hundredths =
                    (u128::from(ratio.numerator) * 10_000 + denominator / 2) / denominator;
                format!("{}.{:02}%", hundredths / 100, hundredths % 100)
            },
        );
        let cells = [
            key,
            number(metrics.input),
            number(metrics.output),
            number(metrics.cached_input),
            number(metrics.cache_write),
            number(metrics.reasoning),
            hit,
            number(metrics.total),
            format!(
                "{}{}",
                coverage_name(row.coverage),
                if open { " (in progress)" } else { "" }
            ),
        ];
        for (width, cell) in widths.iter_mut().zip(&cells) {
            *width = (*width).max(cell.len());
        }
        rows.push(cells);
    }
    for cells in
        std::iter::once(headers).chain(rows.iter().map(|row| row.each_ref().map(String::as_str)))
    {
        write!(out, "{:<width$}", cells[0], width = widths[0])?;
        for (cell, width) in cells[1..8].iter().zip(&widths[1..8]) {
            write!(out, "  {cell:>width$}")?;
        }
        writeln!(out, "  {}", cells[8])?;
    }
    Ok(())
}

pub fn print(report: &Report, json: bool, mut out: impl Write) -> io::Result<()> {
    if json {
        serde_json::to_writer(&mut out, report)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "{} token usage ({}, {}{} coverage)",
            report.command.name(),
            report.timezone.name(),
            coverage_name(report.coverage),
            if report.remote.is_none() {
                " local"
            } else {
                ""
            }
        )?;
        if let (Some(from), Some(to)) = (report.from, report.to)
            && from <= to
        {
            writeln!(out, "{from} to {to}")?;
        }
        table(report, &mut out)?;
        details(report, &mut out)?;
        if let Some(note) = report.calendar_note() {
            writeln!(out, "{note}")?;
        }
    }
    out.flush()
}

pub fn details(report: &Report, mut out: impl Write) -> io::Result<()> {
    if !report.unattributed.is_empty() {
        writeln!(
            out,
            "Unattributed usage (whole scan, excluded from grouped totals)"
        )?;
        for item in &report.unattributed {
            writeln!(
                out,
                "  {} {}  {} tokens",
                item.agent.name(),
                item.session,
                number(item.metrics.total)
            )?;
        }
    }
    for source in &report.sources {
        writeln!(
            out,
            "{} scan ({}, {} duplicate, {} invalid, {} excluded)",
            source.agent.name(),
            coverage_name(source.coverage),
            number(Some(source.duplicates)),
            number(Some(source.invalid)),
            number(Some(source.excluded))
        )?;
        for reason in &source.reasons {
            writeln!(out, "  {reason}")?;
        }
    }
    if let Some(remote) = &report.remote {
        writeln!(out, "Remote usage")?;
        for source in &remote.sources {
            writeln!(
                out,
                "  {} ({}): {}, {}, coverage {}",
                source.agent.name(),
                source.provider,
                source.provenance,
                source.scope,
                coverage_name(source.coverage)
            )?;
            if let Some(lifetime) = source.lifetime_tokens {
                writeln!(out, "    lifetime {} tokens", digits(u128::from(lifetime)))?;
            }
            for meter in &source.quota {
                let left = meter
                    .remaining_percent
                    .or_else(|| meter.used_percent.map(|used| 100.0 - used));
                let left =
                    left.map_or_else(|| "n/a".to_owned(), |value| format!("{value:.1}% left"));
                let reset = meter
                    .resets_at
                    .map_or_else(|| "unknown".to_owned(), |value| value.to_rfc3339());
                writeln!(
                    out,
                    "    quota {}: {}{} resets {}",
                    meter.label,
                    left,
                    meter
                        .status
                        .as_deref()
                        .filter(|status| *status != "ok")
                        .map_or(String::new(), |status| format!(" ({status})")),
                    reset
                )?;
            }
            let mut costs = std::collections::BTreeMap::<Option<String>, (u128, u128)>::new();
            for cost in &source.costs {
                let entry = costs.entry(cost.model.clone()).or_default();
                entry.0 += u128::from(cost.requests);
                entry.1 += u128::from(cost.cost_micro_cents);
            }
            for (model, (requests, micro_cents)) in costs {
                writeln!(
                    out,
                    "    cost {} {}: {} {} requests",
                    source.provider,
                    model.as_deref().unwrap_or("(unknown)"),
                    format_micro_cents_u128(micro_cents),
                    digits(requests)
                )?;
            }
            if !source.reasons.is_empty() {
                writeln!(
                    out,
                    "    reasons: {}",
                    source
                        .reasons
                        .iter()
                        .copied()
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
        }
    }
    Ok(())
}
