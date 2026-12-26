# AgentUsage

AgentUsage is a fast, privacy-first Rust CLI that shows how many tokens your coding agents have used — and how much subscription quota remains — without leaving the terminal. One command opens the static Vista dashboard with global Codex and OpenCode usage when available, automatically falling back to local records per provider. Everything can also run strictly offline with `--local`.

![Remote Vista dashboard with Codex app-server and OpenCode Go quotas](assets/dashboard/04-remote.png)

## Highlights

- **One-command dashboard.** Run `agentusage` for daily totals, today's usage, the last 30 days, stacked provider bars, agent breakdowns, cache hit rates and subscription quotas.
- **Remote-first with independent local fallback.** Selected providers are fetched concurrently using existing authenticated provider connections. Each provider uses one authoritative source at a time; overlapping remote and local observations are never summed.
- **Strict offline mode.** `--local` disables all network requests, provider authentication subprocesses and remote credential access. `--remote` remains accepted as a redundant compatibility flag and conflicts with `--local`.
- **Codex and OpenCode.** Supports Codex rollout records and the official `codex app-server`, plus OpenCode's SQLite database, native OpenCode Go quotas and verified `usage:read` workspace exports.
- **Reports, charts and JSON.** Includes `daily`, `weekly`, `monthly`, `sessions`, `models`, `agents` and `chart` commands with date, agent, model, timezone and presentation filters.
- **Privacy by design.** No telemetry, update checks, external services, daemon, persistent cache or application database. Source records are read-only, and credentials, prompts, responses, tool arguments, source paths and raw session IDs are never exported.

## Compatibility

- **Linux x86_64**, including **WSL2** with Linux filesystem semantics.
- Run as the user who owns the agent records; root access and other users' home directories are not required.
- Local `--local` reporting needs only readable local records and no additional system dependencies.
- macOS and native Windows are not supported.

## Installation

Install the latest release with one command:

```sh
curl -fsSL https://raw.githubusercontent.com/alex-rivas-v/agentusage/main/install.sh | sh
```

The installer downloads the Linux x86_64 binary, checksum file and notices bundle from the latest [GitHub Release](https://github.com/alex-rivas-v/agentusage/releases/latest), verifies the SHA256 checksums before changing anything, and installs to `$HOME/.local/bin/agentusage`. It never uses sudo or edits your shell configuration. It prints a `PATH` instruction if `$HOME/.local/bin` is not already on your `PATH`.

Re-running the command upgrades an existing installation. AgentUsage configuration and credentials are left untouched. The notices bundle is kept at `$HOME/.local/share/agentusage/agentusage-linux-x86_64-notices.tar.gz`; it contains the third-party and Rust standard-library notices for the static build.

### Manual installation

Download `agentusage-linux-x86_64`, `agentusage-linux-x86_64-notices.tar.gz` and `agentusage-linux-x86_64.sha256` from the same [GitHub Release](https://github.com/alex-rivas-v/agentusage/releases/latest) into one directory. In that directory, verify the checksum **before** installing; stop if verification fails.

```sh
sha256sum -c agentusage-linux-x86_64.sha256 &&
  install -Dm755 agentusage-linux-x86_64 "$HOME/.local/bin/agentusage" &&
  "$HOME/.local/bin/agentusage" --version
```

Keep `agentusage-linux-x86_64-notices.tar.gz` with distributions of the binary. Add `$HOME/.local/bin` to your `PATH` if needed.

## Quick start

```sh
# Remote-first dashboard with independent local fallback
agentusage

# Strictly offline local-only dashboard
agentusage --local

# Configure the optional OpenCode workspace history key
agentusage setup opencode

# Reports, filters and historical charts
agentusage --agent codex --timezone utc
agentusage daily --from 2025-01-01 --to 2025-01-31 --timezone utc
agentusage sessions --agent codex --agent opencode
agentusage models --json
agentusage chart --days 30 --metric cached --verbose
```

Remote-first reports use UTC for the report window, today's date, in-progress flags and timestamp-based local fallbacks. Requesting `--timezone local` without `--local` exits with code 2 before contacting providers. See [Commands and options](#commands-and-options) for the full reference.

## Dashboard

Vista shows daily totals for the selected period (`--days 7`, `30`, `60`, or `90`; default 7) alongside today's usage, the last 30 days, stacked provider bars, a provider share bar, and independent breakdown sections for each available agent. `agentusage chart` is an alias of the same visualization and preserves filters and `--metric`. All windows include the end day; set `--to` to select a different date, shown as **End day**.

Each agent section shows the agent name in its assigned color and its total tokens, then renders only the metrics available for the selected period and source: input, cached input, cache write, output, reasoning and cache hit. Unavailable metrics are omitted entirely, genuine zero values render as zero, and empty or `n/a` placeholders are never shown. Remote Codex personal accounts show only the total when no breakdown is available; remote OpenCode Go shows all supported token components and cache hit. Local and mixed sources follow the same rules.

In the dashboard, `~` marks partial coverage, `?` indicates unavailable windows, and `0` indicates observed zero. Today's usage is the ending day's known provider total: if one provider reports the current day, Vista shows that total with `~` for the other provider; if both omit it, today remains unavailable rather than being inferred as zero. Totals reflect the selected authority (verified remote usage when available, or local records for that provider) and never sum overlapping observations. Cache hit is computed per agent from cached input divided by inclusive input for the selected period. Cache and reasoning figures are breakdowns of inclusive input and output and must not be added again. Unattributed usage covers the whole scan and stays outside dated totals.

With remote-first defaults, Vista includes a compact subscription quota section with remaining percentages, progress bars and reset countdowns, and labels remote, local fallback and unavailable quotas. `--local` disables all remote access and shows local-only quota state. Default coverage warnings are compact; pass `--verbose` (or use `--json` or report diagnostics) to see technical reconciliation details and unattributed usage.

The header shows the effective reporting timezone as `UTC` or an explicit UTC offset such as `UTC+02:00`, and the calendar boundary warning appears in the footer. Stacked chart bars, legends, breakdowns and provider shares use mint/turquoise for Codex and lavender for OpenCode. With color disabled, distinct glyphs identify each agent. Narrow terminals show a single column and adapt chart density, labels and wrapping; wider terminals expand the dashboard and spread long-range bars across the available chart width. Use `--ascii` for plain glyphs and `--no-color` or `NO_COLOR=1` to disable ANSI color. Redirected output uses ASCII without color. Interactive terminal reports show a small Vista-style loading indicator on stderr until data is ready; JSON and redirected output omit it.

**Confirmed provider reporting delay:** Codex daily buckets and OpenCode workspace exports can omit the current UTC day or lag recent requests until provider aggregation catches up. Local records remain available with `--local`.

### More previews

Text previews are available for [local](assets/dashboard/01-vista.txt), [remote](assets/dashboard/04-remote.txt) and [mixed-source](assets/dashboard/05-mixed.txt) execution. Colored reference screenshots use the same synthetic fixtures:

![Local Vista dashboard with turquoise Codex and lavender OpenCode stacked bars](assets/dashboard/01-vista.png)

![Mixed-source Vista dashboard with Codex remote, OpenCode local fallback and setup hint](assets/dashboard/05-mixed.png)

## OpenCode history and API key

OpenCode Go quotas work with the native OpenCode login saved by OpenCode itself. Without a separate history key, AgentUsage uses local token records and Vista shows a setup hint. The AgentUsage history key only authorizes the workspace export; it does not authenticate the native quota route. If OpenCode cannot resolve or refresh its own login or its Console/Go endpoints fail, quota can be unavailable while remote history keeps working. A quota and an export can refer to different workspaces. Check the workspace in each account before comparing them.

### Configure OpenCode and key permissions

1. Open [OpenCode Console](https://opencode.ai/console) as a workspace owner or administrator. Choose **Account → Personal API keys → Add API key**.
2. Select **Custom**, set **Usage: Read**, and set **all other permissions to None**.
3. Run `agentusage setup opencode` in a terminal and paste the key at the hidden prompt. Setup checks it before saving anything; never pass the key as a command-line argument or keep it in shell history.
4. Use `agentusage config` to see the credential source. Run `agentusage disconnect opencode` to remove AgentUsage's keyring entry and credentials file entry; revoke the key separately in Console if needed.

Setup and every export check the [credential](https://opencode.ai/docs/console/api/management/) for the restricted preset, a valid owner/admin role and expiry, and exactly [`usage:read`](https://opencode.ai/console/api/v2/llms.txt). Full access, general read-only, extra scopes, expired or revoked keys and unverifiable credentials are rejected. Failed checks skip the [workspace export](https://opencode.ai/docs/console/api/usage-export/) and preserve any available quota. If the CLI cannot provide quota, an existing `OPENCODE_GO_API_KEY` can still supply it independently.

### Credential storage and limitations

- **Secret Service (preferred).** Setup stores the verified key in Linux Secret Service through `secret-tool` using fixed application/purpose attributes. Reports search without requesting an unlock, so a locked or unavailable keyring cannot prompt during reporting.
- **Explicit-consent credentials file (fallback).** When Secret Service is unavailable or locked, such as on headless Linux or WSL, setup explains the limitation and asks before saving `~/.config/agentusage/credentials.json`. **File storage is not encrypted at rest**: anyone who can read your account files can read the key. Decline if plaintext storage is unacceptable.
- **File protections.** The credentials directory is mode `0700`, the file is mode `0600`, ownership is verified, symlinks are rejected, reads are bounded and writes are atomic. Unsafe paths or permissions fail closed; AgentUsage never repairs or follows them.
- **Environment override.** `OPENCODE_USAGE_KEY` remains an optional override and takes precedence over Secret Service and the credentials file. Disconnect leaves the variable in place. Unset it to use stored credentials or disable the override. Keep secrets out of command arguments, shell history and plaintext configuration.
- **Limitations.** Keyring storage requires a working D-Bus Secret Service session and `secret-tool`; otherwise use the consent file or environment override. AgentUsage stores only this dedicated `usage:read` key, never OpenCode's own OAuth login. Secret Service or file backups may retain old copies after rotation; revoke keys in OpenCode Console separately. Disconnect clears only the AgentUsage keyring entry and credentials file, not the environment variable or provider key.

## Commands and options

| Command | Output |
|---|---|
| `agentusage`, `agentusage overview` | One-shot Vista dashboard using global usage and subscription quotas with local fallback. |
| `agentusage daily`, `weekly`, `monthly` | Calendar totals grouped by day, ISO week (Monday start), or month. Defaults to the last 30 days with a dashboard-style stacked agent chart; add `--breakdown` for token cards, `--costs` for reported costs, or `--table` for the full existing table. |
| `agentusage sessions`, `models`, `agents` | Totals grouped by session, provider and model, or agent. `models` defaults to the last 30 days and renders token-share bars; add `--breakdown` for per-model token cards and `--costs` for reported costs. `sessions` defaults to the last 30 days and charts the latest 20 sessions; add `--breakdown` for token cards or `--table` for the full existing session table. |
| `agentusage chart` | Alias of the Vista dashboard for 7, 30, 60, or 90 days. The default is 7; supports `--metric`. |
| `agentusage --days 7\|30\|60\|90` | Select the Vista period for the dashboard or chart (default 7), or the models/sessions/calendar window (default 30). |
| `agentusage --local` | Strictly offline local-only execution: no network, provider authentication subprocesses or remote credential access. |
| `agentusage --remote` | Redundant compatibility flag; remote-first reporting is already the default. Conflicts with `--local`. |
| `agentusage setup opencode` | Verify and store a dedicated history key in Secret Service or, with explicit consent, the credentials file. |
| `agentusage config` | Show the secret-free history credential source without contacting OpenCode. |
| `agentusage disconnect opencode` | Clear the AgentUsage history credential from the keyring and credentials file. |
| `agentusage --help`, `--version` | Usage information or the installed version. |

Configuration commands reject report flags. Common report options: `--days 7|30|60|90` (dashboard/chart period, default 7; models/sessions/calendar window, default 30), `--to DATE`, repeatable `--agent` and exact repeatable `--model` filters, `--timezone utc|local`, `--json`, `--ascii`, `--no-color` and `--verbose`. `models` also accepts `--breakdown` to add the per-model token breakdown cards and `--costs` to add the provider-reported cost table; both are omitted by default, can be combined, and conflict with `--json`. `sessions` accepts `--breakdown` for per-session cards or `--table` for the full existing session table; both are omitted by default and conflict with `--json`, and `--breakdown` also conflicts with `--table`. `daily`, `weekly` and `monthly` accept `--breakdown` for per-period cards, `--costs` for reported costs, or `--table` for the full existing calendar table; these are omitted by default, `--breakdown` and `--costs` can be combined, and all conflict with `--json` while `--breakdown` conflicts with `--table`. `--from` is available on daily/weekly/monthly/session/model/agent reports, not on the dashboard or chart.

Reports, charts, and the dashboard accept repeatable `--agent` and exact, repeatable `--model` filters. Reports take inclusive `--from` and `--to` dates. The chart and dashboard accept `--days` (7, 30, 60 or 90; default 7) and `--to`, deriving the start date from the selected window. `models`, `sessions`, `daily`, `weekly` and `monthly` default to the last 30 days ending on `--to` or today, accept `--days` (7, 30, 60 or 90), and cannot combine `--days` with `--from`; an explicit `--from` keeps the open-ended historical range. The `sessions` chart shows the latest 20 sessions by recent activity; older sessions remain in JSON and `--table`. Chart metrics are `total`, `input`, `output`, `cached`, and `reasoning`. Global filters and `--json` work without an explicit subcommand, defaulting to the overview dashboard.

### Command examples

```sh
agentusage --agent codex --json
agentusage --local --to 2025-01-03 --no-color
agentusage daily --from 2025-01-01 --to 2025-01-31 --timezone utc
agentusage models --agent codex --agent opencode --json
agentusage chart --days 30 --metric cached --verbose
agentusage overview --ascii --no-color
```

### JSON, timezones and exit codes

Use `--json` on any report command for exact integers and `null` for unavailable measurements. Use a parser that preserves large integers. For `overview`, the report keeps at least 30 daily rows for the Last 30 days sidebar, while the headline, per-agent totals, additive per-agent `token_breakdown`, `cache_hit_ratio` and top-level breakdown follow the selected `--days` period. Existing report and local-only JSON shapes remain compatible. The cache hit ratio is an exact fraction or `null` if undefined.

In JSON, `timezone` governs the window and timestamps. `remote.sources[].bucket_timezone` describes the selected usage data (`utc` or `undocumented`). `remote.calendar` is `utc`, `codex_native` for Codex-only remote history, or `mixed_by_date_label` when that history shares a report with other selected agents. Reported costs follow the same inclusive dates and exact model filters as usage. Quota and lifetime observations retain their provider scope.

Remote-first reports use UTC for the report window, today's date, in-progress flags and all timestamp-based local fallbacks. OpenCode exports supply UTC days. Codex supplies calendar labels with undocumented boundaries. AgentUsage preserves those labels through filtering and grouping. A combined total matches equal date labels across providers and may cover different hours. For a common calendar derived from timestamps, use `--local --timezone utc` or `--local --timezone local`. Local-only reports default to local time. Requesting `--timezone local` without `--local` exits with code 2 before contacting providers.

| Exit code | Meaning |
|---|---|
| 0 | Complete coverage for the selected authority, or successful configuration, help or version output. |
| 1 | Partial or unavailable data, or a failed configuration operation. |
| 2 | Invalid arguments. |
| 3 | Fatal error, such as a token sum overflow or output failure. |

## Privacy and security

AgentUsage has no telemetry, update checks, accounts, or external services. It opens local source records read-only and processes usage metadata in memory. It keeps no persistent usage database or cache. It never changes source records or exports prompts, responses, tool arguments, raw session IDs, or source paths. Session labels such as `s1` are generated for each report. Output can include provider and model names from usage metadata.

The official Codex app-server and OpenCode CLI own their logins and may update authentication, databases, sidecars and runtime state. AgentUsage requests usage and limits only. It never copies provider databases or reads OAuth credentials. OpenCode runs with its normal data and state directories and a private working directory, home, cache, runtime and configuration; if a quota wrapper needs the real home directory, one bounded retry reuses `HOME` while keeping the XDG configuration, cache, runtime and temporary paths isolated. It can run migrations on startup.

**OpenCode startup limitation.** AgentUsage disables project configuration, updates, model fetching and automations in its private configuration. OpenCode 2.5.1 and 2.6.0 still start a scheduler that can wake previously queued work. With 2.5.1 a due automation was deferred for an hour in testing; 2.6.4 on WSL2 was exercised for quota and history behavior but its scheduler was not re-audited. AgentUsage cannot guarantee that the CLI will never resume an automation or inference, or restrict all provider-managed traffic. Use `--local` for guaranteed offline, read-only reporting.

Direct requests use system curl with fixed OpenCode HTTPS URLs, GET, disabled user configuration and proxies, no redirects and bearer headers supplied through stdin. Use trusted executable paths, provider installations, saved Console origins and a trusted desktop session. Only allowlisted environment variables reach child processes. The inspection response is discarded after validation. Reports exclude identifiers, headers, raw provider bodies and credentials.

CSV response bytes and decoded text can transiently contain member identifiers and emails. The CSV parser skips user fields during row projection, retaining only day/model aggregates for `opencode-go`. Quota and account JSON may also contain transient metadata. Only selected fields enter reports. Limits include 64 MiB per CSV, 500,000 rows including the header, 1 MiB per field and 16,384 day/model groups. Exceeding a limit rejects that observation. `--local` skips all remote processing and credential access.

## Build from source

To build from a source checkout, use Rust and Cargo with edition 2024 support, plus a C compiler and linker for bundled SQLite. The v0.1.0 build was verified with Rust 1.100.1.

```sh
cargo install --path . --locked
agentusage --version
```

### Static Linux build

Run `sh scripts/release-linux.sh` from a Linux x86_64 checkout. Use Rust 1.100.1 with the `x86_64-unknown-linux-musl` standard library and Rust documentation component, a host C toolchain, musl development headers and compiler wrapper, GNU binutils, tar, gzip and coreutils. The default C compiler for bundled SQLite is `x86_64-linux-musl-gcc`. For a toolchain named `musl-gcc`, use the following command.

```sh
CC_x86_64_unknown_linux_musl=musl-gcc sh scripts/release-linux.sh
```

The script uses the lockfile, checks the executable version and ELF linkage, and writes the binary, license bundle and SHA256 list under `target/release/`. Distribute all three together. The bundle includes [third-party notices](THIRD_PARTY_LICENSES) and the standard library notices from the build toolchain. Different toolchains or hosts can produce different bytes.

## Requirements and limitations

**Runtime requirements**

- Linux x86_64, including WSL2 with the same Linux filesystem semantics. Run as the user who owns the agent records; root access and other users' home directories are not required.
- Local reporting (`--local`) needs only readable local records and no additional system dependencies.
- Remote Codex reporting uses the official `codex app-server` executable on `PATH` (or `AGENTUSAGE_CODEX_BIN`/`CODEX_BIN`).
- Native OpenCode quota uses the official `opencode` CLI on `PATH` (or `AGENTUSAGE_OPENCODE_BIN`/`OPENCODE_BIN`). OpenCode workspace history uses `curl` (or `AGENTUSAGE_CURL_BIN`) independently of that CLI.
- Preferred credential storage uses a working Linux Secret Service session and `secret-tool`; headless/WSL setups can use the explicit-consent credentials file or `OPENCODE_USAGE_KEY`.
- Files must be accessible to the current user with the required read-only filesystem semantics. AgentUsage keeps no daemon, persistent cache or application database.

**Compatibility and limitations**

- **Codex.** Tested against token-usage JSONL rollouts in active and archived sessions, including subagent/Guardian attribution, separate rollout-ID filenames, and historical `token_count`-only rollouts. Set `CODEX_HOME` to override `~/.codex`. The first `session_meta` row identifies the rollout; same-ID metadata updates are applied and copied ancestor metadata in forks is ignored. Legacy `token_count` rollouts are recovered only through verified incremental cumulative advances; repeated snapshots are ignored and ambiguous advances or conflicting identities leave partial coverage. Compressed rollouts remain outside the supported format. Unreconciled or changing records can leave partial coverage.
- **OpenCode.** Tested against the 2.5.1 and 2.6.4 SQLite storage formats. Compatibility is determined from the required database structure and each assistant record's JSON shape rather than the application version stored on the session, so mixed historical sessions are read and incompatible records are excluded or flagged instead of silently accepted. Inherited fork messages copied before the fork's creation time are excluded using OpenCode's accounting semantics. The default database is `$XDG_DATA_HOME/opencode/opencode.db`, with `~/.local/share` as the default data directory. Set `OPENCODE_DB` to an absolute database path or a filename under the OpenCode data directory. A cleanly closed WAL database without sidecars is read through a validated immutable read-only fallback that retries if the database changes concurrently. If SQLite cannot obtain a safe snapshot (for example a WAL with missing or unusable SHM), that source is reported as unavailable.
- **WSL.** WSL2 uses the same Linux filesystem semantics and explicit-consent credentials file fallback. OpenCode 2.6.4 was exercised on WSL2 for quota and remote history separately; the scheduler limitation above still applies. Other source formats or filesystems can yield incomplete or unavailable results.
- **Remote integrations.** Remote reporting is the default with independent per-provider local fallback. Codex remote uses `account/rateLimits/read` and `account/usage/read` over the official app-server, so daily history is total-only and has no input/output/cache/reasoning or model breakdown; its dashboard section shows only the total, and model/session reports and model filters fall back locally. OpenCode Go remote supports 7/30/90 UTC-day ranges, filters exactly `provider == opencode-go`, reports rolling/weekly/monthly quota (including millisecond reset timestamps from the current limits endpoint), model tokens and reported costs, and falls back locally for older ranges, missing credentials or provider failures. Native quotas use OpenCode's own saved login and were exercised with OpenCode 2.5.1 and 2.6.0 on Linux and 2.6.4 on WSL2. The bounded CLI quota deadline allows the provider's 15-second internal limits window plus startup overhead. History uses a dedicated AgentUsage key and `curl` independently of OpenCode's login, CLI availability and native quota. OpenCode reports HTTP 503 from its limits route when credential resolution/refresh or its authenticated Console/Go requests fail; AgentUsage then marks native quota unavailable without affecting remote history. An existing `OPENCODE_GO_API_KEY` can supply quota independently. Workspace exports can lag new requests, including the current UTC day, and include traffic outside Go; AgentUsage excludes non-Go provider rows. Missing dates remain unavailable rather than zero; failures degrade to the existing local adapters. A provider using local fallback reports this device's records, while a remote history key reports workspace totals, so totals can legitimately differ between machines unless both use the same authority and scope. Use `--local` for strictly offline local-only execution.
- Retention, unreadable sources, absent days, and incomplete records limit coverage. Billing estimates and live monitoring remain outside scope.

**Build requirements**

- Rust 1.100.1 with edition 2024 support, Cargo and the lockfile.
- A C compiler and linker for bundled SQLite. The static Linux build script additionally needs the `x86_64-unknown-linux-musl` standard library and Rust documentation, musl development headers, a compiler wrapper, GNU binutils, tar, gzip and coreutils. The v0.1.0 build was verified with Rust 1.100.1.

See the [changelog](CHANGELOG.md) for release notes and the [MIT license](LICENSE) for terms.
