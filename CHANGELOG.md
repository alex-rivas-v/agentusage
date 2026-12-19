# Changelog

## 0.1.0 — Initial public release

AgentUsage is a privacy-first Rust CLI for inspecting token usage and subscription quotas recorded by Codex and OpenCode on Linux x86_64, including WSL2.

### Highlights

- **Remote-first Vista dashboard.** Run `agentusage` without arguments for the static Vista dashboard with global account/workspace usage and subscription quotas when available. Selected providers are fetched concurrently and fall back independently to local records when remote access is unavailable or unsupported. Overlapping remote and local observations for the same provider are never summed.
- **Strict offline mode.** `--local` disables all network requests, provider authentication subprocesses and remote credential access. `--remote` remains accepted as a redundant compatibility flag and conflicts with `--local`.
- **Codex support.** Local read-only inspection of Codex rollout JSONL records, including input, cached input, cache write, output, reasoning and cache hit metrics. Remote mode reuses the official `codex app-server` login over its documented interface for account usage, daily history and 5-hour/weekly quotas.
- **OpenCode support.** Local read-only inspection of the OpenCode SQLite database through a protected read-only VFS without copying or modifying source files, including mixed 2.5.1 and 2.6.4 sessions and cleanly closed databases without WAL/SHM sidecars. Remote mode uses the official OpenCode CLI's saved login for rolling/weekly/monthly Go quotas and a dedicated, verified `usage:read` workspace key for 7/30/90-day OpenCode Go usage exports.
- **Credential handling.** `agentusage setup opencode` validates the restricted preset, role, expiry and exact `usage:read` scope before storing the key in Linux Secret Service or, with explicit consent, an unencrypted credentials file with strict permissions. `agentusage config` reports the credential source without contacting providers; `agentusage disconnect opencode` clears only AgentUsage's stored credential. `OPENCODE_USAGE_KEY` and `OPENCODE_GO_API_KEY` environment overrides are supported.
- **Reports and charts.** Vista dashboard plus `daily`, `weekly` (ISO weeks, Monday start), `monthly`, `sessions`, `models`, `agents` and `chart` commands with date, agent, model, timezone and presentation filters. Stable JSON output uses exact integers and `null` for unavailable measurements. `--days` supports 7/30/60/90-day windows; static historical charts use Unicode blocks with ASCII and no-color fallbacks and adapt to terminal width.
- **Explicit accounting.** Remote provenance, scope, freshness, coverage and fallback are reported. Provider quota percentages, token counts and reported costs remain separate metrics. Missing or unavailable observations are never inferred as zero, partial coverage is marked, and cache/reasoning breakdowns are not double-counted.
- **Privacy and portability.** No telemetry, update checks, external services, daemon, persistent cache or application database. AgentUsage never exports prompts, responses, tool arguments, raw session IDs, source paths or credentials. The release is a static Linux x86_64 executable with a license/notices bundle and SHA-256 checksums.

### Fixed

- Codex local accounting now validates canonical thread, root-session and causal-root-turn identities for subagents and Guardian instead of requiring all identities to equal the rollout/main thread ID. Copied ancestor session metadata in forks is distinguished from same-ID metadata updates, while genuine identity conflicts and malformed metadata remain partial coverage.
- Codex rollout discovery accepts valid filenames with a separate rollout ID and combines distinct immutable rollout files for one thread without treating them as conflicting copies. Duplicate copies across active and archived locations remain deduplicated.
- Historical `token_count`-only Codex rollouts are recovered from verified incremental `last_token_usage` advances. Repeated cumulative snapshots are ignored, ambiguous cumulative jumps are skipped with partial coverage, compaction checkpoints are not counted as extra increments, and mixed legacy/modern files avoid double counting.
- Cumulative counter disagreements in Codex records now retain independently valid usage increments and flag partial coverage instead of discarding the increment. Invalid usage vectors remain excluded.
- Missing-identity checks no longer fabricate usage; copied fork history and inherited records are ignored or excluded safely, and records whose canonical identity can be established resume counting.
- OpenCode local accounting no longer rejects sessions solely because `session_v2.version` differs from `2.5.1`. Compatibility now follows the required table structure and individual assistant record shapes, preserving reconciliation and partial-coverage diagnostics for mixed and future compatible records.
- OpenCode fork history copied before the fork's creation time is excluded from local counting and reconciliation, matching OpenCode accounting semantics and preventing double counting.

### Known limitations

- Targets Linux x86_64 and WSL2; macOS and native Windows are not supported.
- Remote Codex daily history is total-only with no token-component or model breakdown and uses undocumented calendar boundaries.
- OpenCode Go workspace history requires a dedicated `usage:read` key and workspace exports can lag requests or include the current UTC day incomplete. Native `opencode` CLI startup may run migrations and starts an automation scheduler even with automations disabled in AgentUsage's private configuration; use `--local` for guaranteed offline, read-only reporting.
- Supported source formats reflect the versions tested in the documentation; compressed Codex rollouts and incompatible OpenCode schemas or record shapes are outside the supported contract and are excluded or reported as partial coverage. Ambiguous legacy Codex cumulative advances are skipped rather than guessed.
