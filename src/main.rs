mod adapters;
mod chart;
mod overview;
mod pager;
mod progress;
mod remote;
mod render;
mod report;
mod usage;

use std::{env, io, path::PathBuf, process::ExitCode};

use chrono::{Days, NaiveDate, Utc};
use clap::{Args, ColorChoice, Parser, Subcommand, error::ErrorKind};

use crate::{
    report::{Group, Selection, Zone},
    usage::{Agent, Coverage},
};

#[derive(Parser)]
#[command(version, about = "Inspect recorded agent token usage and subscription quotas", color = ColorChoice::Never)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    common: CommonArgs,
    /// Use local records only: no network, provider subprocesses or remote credentials.
    #[arg(long, global = true, conflicts_with = "remote")]
    local: bool,
    /// Retained for compatibility; remote reporting is enabled by default.
    #[arg(long, global = true)]
    remote: bool,
    /// Report period in calendar days ending on --to or today for overview, chart, models and sessions [default: 7 for overview/chart, 30 for models/sessions] [possible values: 7, 30, 60, 90].
    #[arg(long, global = true, value_parser = chart_days)]
    days: Option<u64>,
    /// Use plain ASCII instead of Unicode.
    #[arg(long, global = true, conflicts_with = "json")]
    ascii: bool,
    /// Show detailed source diagnostics and unattributed usage.
    #[arg(short, long, global = true, conflicts_with = "json")]
    verbose: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Configure global OpenCode usage in Secret Service or a credentials file.
    Setup {
        #[arg(value_parser = ["opencode"])]
        provider: String,
    },
    /// Show the credential source without contacting providers.
    Config,
    /// Remove only the AgentUsage stored credential.
    Disconnect {
        #[arg(value_parser = ["opencode"])]
        provider: String,
    },
    /// Show the usage dashboard (default).
    Overview,
    /// Show token usage by calendar day.
    Daily(CalendarArgs),
    /// Show token usage by ISO week (Monday to Sunday).
    Weekly(CalendarArgs),
    /// Show token usage by calendar month.
    Monthly(CalendarArgs),
    /// Show token usage by session.
    #[command(alias = "session")]
    Sessions(SessionsArgs),
    /// Show token usage by provider and model.
    #[command(alias = "model")]
    Models(ModelsArgs),
    /// Show token usage by agent.
    #[command(alias = "agent")]
    Agents(ReportArgs),
    /// Alias of the Vista dashboard for historical token usage.
    Chart(ChartArgs),
}

#[derive(Args)]
struct ReportArgs {
    #[arg(long, value_parser = date)]
    from: Option<NaiveDate>,
}

#[derive(Args)]
struct CalendarArgs {
    #[command(flatten)]
    report: ReportArgs,
    /// Show per-period token breakdown cards below the chart.
    #[arg(long, conflicts_with_all = ["json", "table"])]
    breakdown: bool,
    /// Show the full calendar table instead of the chart.
    #[arg(long, conflicts_with = "json")]
    table: bool,
    /// Show provider-reported costs below the chart.
    #[arg(long, conflicts_with = "json")]
    costs: bool,
}

#[derive(Args)]
struct SessionsArgs {
    #[command(flatten)]
    report: ReportArgs,
    /// Show per-session token breakdown cards below the chart.
    #[arg(long, conflicts_with_all = ["json", "table"])]
    breakdown: bool,
    /// Show the full session table instead of the chart.
    #[arg(long, conflicts_with = "json")]
    table: bool,
}

#[derive(Args)]
struct ModelsArgs {
    #[command(flatten)]
    report: ReportArgs,
    /// Show per-model token breakdown cards below the chart.
    #[arg(long, conflicts_with = "json")]
    breakdown: bool,
    /// Show provider-reported costs below the chart.
    #[arg(long, conflicts_with = "json")]
    costs: bool,
}

#[derive(Args)]
struct ChartArgs {
    #[arg(long, value_enum, default_value = "total")]
    metric: chart::Metric,
}

#[derive(Args, Default)]
struct CommonArgs {
    #[arg(long, value_enum, global = true)]
    agent: Vec<Agent>,
    /// Include these exact model IDs (repeatable).
    #[arg(long, global = true)]
    model: Vec<String>,
    #[arg(long, value_parser = date, global = true)]
    to: Option<NaiveDate>,
    /// UTC for remote-first reports. Local time is the default with --local.
    #[arg(long, value_enum, global = true)]
    timezone: Option<Zone>,
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, conflicts_with = "json", global = true)]
    no_color: bool,
}

fn chart_days(value: &str) -> Result<u64, &'static str> {
    match value {
        "7" => Ok(7),
        "30" => Ok(30),
        "60" => Ok(60),
        "90" => Ok(90),
        _ => Err("expected 7, 30, 60 or 90 days"),
    }
}

fn date(value: &str) -> Result<NaiveDate, &'static str> {
    if value.len() == 10
        && value.as_bytes().iter().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                *b == b'-'
            } else {
                b.is_ascii_digit()
            }
        })
    {
        NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .ok()
            .filter(report::supported_date)
            .ok_or("invalid calendar date")
    } else {
        Err("expected YYYY-MM-DD")
    }
}

fn codex_root() -> Option<PathBuf> {
    env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|path| path.join(".codex")))
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) => {
            return if e.print().is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(3)
            };
        }
        Err(_) => {
            eprintln!("Invalid arguments. Run agentusage --help.");
            return ExitCode::from(2);
        }
    };
    let now = Utc::now();
    let remote = cli.remote || !cli.local;
    let ascii = cli.ascii;
    let verbose = cli.verbose;
    let mut overview = false;
    let mut models_breakdown = false;
    let mut models_costs = false;
    let mut sessions_breakdown = false;
    let mut sessions_table = false;
    let mut calendar_breakdown = false;
    let mut calendar_table = false;
    let mut calendar_costs = false;
    let (group, from, chart) = match cli.command.unwrap_or(Command::Overview) {
        command @ (Command::Setup { .. } | Command::Config | Command::Disconnect { .. }) => {
            if cli.local
                || cli.remote
                || cli.ascii
                || cli.verbose
                || cli.common.json
                || cli.common.no_color
                || !cli.common.model.is_empty()
                || !cli.common.agent.is_empty()
                || cli.common.to.is_some()
                || cli.common.timezone.is_some()
                || cli.days.is_some()
            {
                eprintln!("Report flags cannot be used with configuration commands.");
                return ExitCode::from(2);
            }
            let result = match command {
                Command::Setup { .. } => remote::config::setup(),
                Command::Disconnect { .. } => remote::config::disconnect(),
                _ => remote::config::show(),
            };
            return match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(message) => {
                    eprintln!("{message}");
                    ExitCode::from(1)
                }
            };
        }
        Command::Overview => {
            overview = true;
            (Group::Overview, None, None)
        }
        Command::Daily(args) => {
            calendar_breakdown = args.breakdown;
            calendar_table = args.table;
            calendar_costs = args.costs;
            (Group::Daily, args.report.from, None)
        }
        Command::Weekly(args) => {
            calendar_breakdown = args.breakdown;
            calendar_table = args.table;
            calendar_costs = args.costs;
            (Group::Weekly, args.report.from, None)
        }
        Command::Monthly(args) => {
            calendar_breakdown = args.breakdown;
            calendar_table = args.table;
            calendar_costs = args.costs;
            (Group::Monthly, args.report.from, None)
        }
        Command::Sessions(args) => {
            sessions_breakdown = args.breakdown;
            sessions_table = args.table;
            (Group::Sessions, args.report.from, None)
        }
        Command::Models(args) => {
            models_breakdown = args.breakdown;
            models_costs = args.costs;
            (Group::Models, args.report.from, None)
        }
        Command::Agents(args) => (Group::Agents, args.from, None),
        Command::Chart(args) => (Group::Chart, None, Some(args.metric)),
    };
    let CommonArgs {
        mut agent,
        model,
        mut to,
        timezone,
        json,
        no_color,
    } = cli.common;
    let timezone = match (remote, timezone) {
        (true, Some(Zone::Local)) => {
            eprintln!("Use --local for --timezone local. Remote reports preserve provider days.");
            return ExitCode::from(2);
        }
        (true, _) => Zone::Utc,
        (false, zone) => zone.unwrap_or_default(),
    };
    let models = matches!(group, Group::Models);
    let sessions = matches!(group, Group::Sessions);
    let calendar = matches!(group, Group::Daily | Group::Weekly | Group::Monthly);
    if cli.days.is_some() && !overview && chart.is_none() && !models && !sessions && !calendar {
        eprintln!(
            "--days is only supported for the dashboard, chart, models, sessions and calendar reports."
        );
        return ExitCode::from(2);
    }
    if (models || sessions || calendar) && from.is_some() && cli.days.is_some() {
        eprintln!("--from cannot be combined with --days.");
        return ExitCode::from(2);
    }
    let days = cli.days.unwrap_or(if models || sessions || calendar {
        30
    } else {
        7
    }) as usize;
    let report_range = if overview || (chart.is_some() && !json) {
        days.max(30)
    } else {
        days
    };
    let window = if overview || chart.is_some() {
        Some(report_range as u64)
    } else if (models || sessions || calendar) && from.is_none() {
        Some(days as u64)
    } else {
        None
    };
    let from = if let Some(days) = window {
        let end = *to.get_or_insert_with(|| timezone.day(now));
        let Some(start) = end
            .checked_sub_days(Days::new(days - 1))
            .filter(report::supported_date)
        else {
            eprintln!("The requested {} dates are out of range.", group.name());
            return ExitCode::from(2);
        };
        Some(start)
    } else {
        from
    };
    if from.zip(to).is_some_and(|(from, to)| from > to) {
        eprintln!("The start date must be on or before the end date.");
        return ExitCode::from(2);
    }
    if agent.is_empty() {
        agent.extend([Agent::Codex, Agent::OpenCode]);
    }
    agent.sort_unstable();
    agent.dedup();
    let selection = Selection {
        sources: &agent,
        models: &model,
        from,
        to,
        timezone,
        remote,
    };
    let report = {
        let _loading = (!json)
            .then(|| progress::Spinner::start(remote, ascii))
            .flatten();
        report::build(group, selection, codex_root().as_deref(), now)
    };
    let report = match report {
        Ok(report) => report,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(3);
        }
    };
    let stdout = io::stdout();
    let (result, coverage) = if overview {
        let dashboard = overview::Overview::new(report, now, days, chart::Metric::Total);
        (
            dashboard.print(json, ascii, no_color, verbose, &stdout),
            dashboard.coverage(),
        )
    } else if let Some(metric) = chart {
        if json {
            let history = chart::History::new(report, metric);
            let coverage = history.report.coverage;
            (history.print_json(&stdout), coverage)
        } else {
            let dashboard = overview::Overview::new(report, now, days, metric);
            let coverage = dashboard.coverage();
            (
                dashboard.print(false, ascii, no_color, verbose, &stdout),
                coverage,
            )
        }
    } else if !json && matches!(report.command, Group::Models) {
        let coverage = report.coverage;
        (
            overview::print_models(
                &report,
                now,
                overview::ViewOptions {
                    ascii,
                    no_color,
                    verbose,
                    breakdown: models_breakdown,
                    costs: models_costs,
                },
                &stdout,
            ),
            coverage,
        )
    } else if !json && matches!(report.command, Group::Sessions) {
        let coverage = report.coverage;
        let result = if sessions_table {
            let mut buffer = Vec::new();
            match render::print(&report, false, &mut buffer) {
                Ok(()) => pager::write(&stdout, &buffer),
                Err(error) => Err(error),
            }
        } else {
            overview::print_sessions(
                &report,
                now,
                overview::ViewOptions {
                    ascii,
                    no_color,
                    verbose,
                    breakdown: sessions_breakdown,
                    costs: false,
                },
                &stdout,
            )
        };
        (result, coverage)
    } else if !json
        && matches!(
            report.command,
            Group::Daily | Group::Weekly | Group::Monthly
        )
    {
        let coverage = report.coverage;
        let noun = match report.command {
            Group::Daily => "day",
            Group::Weekly => "week",
            _ => "month",
        };
        let result = if calendar_table {
            let mut buffer = Vec::new();
            match render::print(&report, false, &mut buffer) {
                Ok(()) => pager::write(&stdout, &buffer),
                Err(error) => Err(error),
            }
        } else {
            overview::print_calendar(
                &report,
                now,
                overview::ViewOptions {
                    ascii,
                    no_color,
                    verbose,
                    breakdown: calendar_breakdown,
                    costs: calendar_costs,
                },
                noun,
                &stdout,
            )
        };
        (result, coverage)
    } else {
        let result = render::print(&report, json, stdout.lock());
        (result, report.coverage)
    };
    if result.is_err() {
        eprintln!("Could not write the report.");
        return ExitCode::from(3);
    }
    ExitCode::from(u8::from(coverage != Coverage::Complete))
}
