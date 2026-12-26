use std::{
    fs,
    os::unix::{fs::MetadataExt, fs::symlink},
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

const FIXTURE: &str = include_str!("fixtures/accounting.synthetic.jsonl");
const NAME: &str = "rollout-2025-01-01T23-59-59-00000000-0000-4000-8000-000000000001.jsonl";
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "agentusage-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write_named(&self, subdir: &str, name: &str, data: &str) -> PathBuf {
        let directory = self.0.join(subdir);
        fs::create_dir_all(&directory).unwrap();
        let file = directory.join(name);
        fs::write(&file, data).unwrap();
        file
    }

    fn write(&self, subdir: &str, data: &str) -> PathBuf {
        self.write_named(subdir, NAME, data)
    }

    fn network_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agentusage"));
        command
            .env("HOME", &self.0)
            .env("CODEX_HOME", &self.0)
            .env("OPENCODE_DB", self.0.join("opencode.db"));
        command
    }

    fn command(&self) -> Command {
        let mut command = self.network_command();
        command.arg("--local");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn report(&self, args: &[&str], exit: i32) -> Value {
        let mut args_with_agent = vec!["--agent", "codex"];
        args_with_agent.extend_from_slice(args);
        self.daily(&args_with_agent, exit)
    }

    fn daily(&self, args: &[&str], exit: i32) -> Value {
        let mut command = vec!["daily", "--json", "--timezone", "utc"];
        if !args.iter().any(|arg| *arg == "--from" || *arg == "--to") {
            command.extend(["--from", "2025-01-01"]);
        }
        command.extend_from_slice(args);
        let output = self.run(&command);
        assert_eq!(output.status.code(), Some(exit));
        assert!(output.stderr.is_empty());
        let serialized = String::from_utf8(output.stdout).unwrap();
        assert!(!serialized.contains("SYNTHETIC_PRIVATE_SENTINEL"));
        assert!(!serialized.contains("synthetic-response"));
        assert!(!serialized.contains(NAME));
        assert!(!serialized.contains(&*self.0.to_string_lossy()));
        assert!(!serialized.contains('\u{1b}'));
        serde_json::from_str(&serialized).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn counts_inclusive_usage_once_and_preserves_zero_and_gaps() {
    let source = Fixture::new();
    let active = source.write("sessions/2025/01/01", FIXTURE);
    let archived = source.write("archived_sessions", FIXTURE);
    let before = fs::metadata(&active).unwrap();
    let output = source.report(&[], 1);
    let after = fs::metadata(&active).unwrap();
    assert_eq!(
        (before.mtime(), before.mtime_nsec()),
        (after.mtime(), after.mtime_nsec())
    );
    assert_eq!(
        (before.atime(), before.atime_nsec()),
        (after.atime(), after.atime_nsec())
    );
    assert_eq!(fs::read_to_string(active).unwrap(), FIXTURE);
    assert_eq!(fs::read_to_string(archived).unwrap(), FIXTURE);
    assert_eq!(output["sources"][0]["coverage"], "complete");
    assert_eq!(output["sources"][0]["duplicates"], 2);
    assert_eq!(output["coverage"], "partial");
    assert_eq!(output["rows"][0]["metrics"]["total"], 120);
    assert_eq!(output["rows"][0]["metrics"]["cached_input"], 60);
    assert_eq!(output["rows"][0]["metrics"]["reasoning"], 5);
    assert_eq!(output["rows"][1]["coverage"], "unavailable");
    assert!(output["rows"][1]["metrics"]["total"].is_null());
    assert_eq!(output["rows"][2]["metrics"]["total"], 0);
    assert_eq!(
        source.report(&["--from", "2025-01-01", "--to", "2025-01-01"], 0)["rows"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn isolates_malformed_and_truncated_data_from_the_output() {
    let source = Fixture::new();
    let bytes = format!(
        "{FIXTURE}broken SYNTHETIC_PRIVATE_SENTINEL\n{{\"type\":\"SYNTHETIC_PRIVATE_SENTINEL\""
    );
    source.write("archived_sessions", &bytes);
    let output = source.report(&["--from", "2025-01-01", "--to", "2025-01-01"], 1);
    assert_eq!(output["rows"][0]["metrics"]["total"], 120);
    assert_eq!(output["sources"][0]["invalid"], 1);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["incomplete_record", "invalid_record"])
    );
}

#[test]
fn excludes_conflicting_replay_even_when_the_other_copy_is_consistent() {
    let source = Fixture::new();
    source.write("archived_sessions", FIXTURE);
    source.write(
        "sessions/2025/01/01",
        &FIXTURE.replace("synthetic-model", "other-model"),
    );
    let output = source.report(&["--from", "2025-01-01", "--to", "2025-01-01"], 1);
    assert_eq!(output["coverage"], "unavailable");
    assert_eq!(output["sources"][0]["excluded"], 4);
    assert!(output["rows"][0]["metrics"]["total"].is_null());
}

#[test]
fn quarantines_disputed_deltas_before_date_filtering() {
    let source = Fixture::new();
    // Alter the increment and its turn together, leaving the thread counter unchanged.
    let revised = FIXTURE
        .lines()
        .map(|line| {
            let mut row: Value = serde_json::from_str(line).unwrap();
            if row["type"] == "token_usage_record"
                && row["payload"]["response_id"] == "synthetic-response-1"
            {
                for path in ["usage", "turn_token_usage"] {
                    row["payload"][path]["output_tokens"] = Value::from(21);
                    row["payload"][path]["total_tokens"] = Value::from(121);
                }
            }
            format!("{row}\n")
        })
        .collect::<String>();
    source.write("sessions", &revised);
    let output = source.report(&["--from", "2025-01-03"], 1);
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["counter_mismatch"])
    );
    assert_eq!(output["rows"][0]["metrics"]["total"], 0);
    assert_eq!(output["rows"][0]["coverage"], "partial");
    let all = source.report(&[], 1);
    assert_eq!(all["rows"][0]["metrics"]["total"], 121);
    assert_eq!(
        all["sources"][0]["reasons"],
        serde_json::json!(["counter_mismatch"])
    );
}

#[test]
fn missing_input_stays_unknown_with_known_output() {
    let source = Fixture::new();
    source.write(
        "sessions",
        &FIXTURE.replacen("\"input_tokens\":100,", "", 1),
    );
    let output = source.report(&["--from", "2025-01-01", "--to", "2025-01-01"], 1);
    assert_eq!(output["rows"][0]["metrics"]["output"], 20);
    assert!(output["rows"][0]["metrics"]["input"].is_null());
    assert!(output["rows"][0]["metrics"]["total"].is_null());
}

#[test]
fn legacy_token_count_rollouts_recover_and_symlinks_are_skipped() {
    let source = Fixture::new();
    let legacy: String = FIXTURE
        .lines()
        .filter(|l| !l.contains("token_usage_record"))
        .map(|line| format!("{line}\n"))
        .collect();
    let file = source.write("archived_sessions", &legacy);
    fs::create_dir(source.0.join("sessions")).unwrap();
    symlink(file, source.0.join("sessions").join(NAME)).unwrap();
    let output = source.report(&[], 1);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["read_error"])
    );
    assert_eq!(output["rows"][0]["metrics"]["total"], 120);
    assert_eq!(output["rows"][2]["metrics"]["total"], 0);
    assert_eq!(output["sources"][0]["duplicates"], 0);
}

#[test]
fn invalid_options_do_not_echo_the_value() {
    let source = Fixture::new();
    let output = source.run(&["daily", "--from", "SYNTHETIC_PRIVATE_SENTINEL"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        !String::from_utf8(output.stderr)
            .unwrap()
            .contains("SYNTHETIC_PRIVATE_SENTINEL")
    );
}

#[test]
fn local_date_conversion_and_unavailable_agent_selection() {
    let source = Fixture::new();
    source.write("sessions", FIXTURE);
    let output = Command::new(env!("CARGO_BIN_EXE_agentusage"))
        .env("CODEX_HOME", &source.0)
        .env("OPENCODE_DB", source.0.join("opencode.db"))
        .env("TZ", "Etc/GMT-2")
        .args([
            "daily",
            "--local",
            "--json",
            "--agent",
            "codex",
            "--agent",
            "opencode",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-03",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["timezone"], "local");
    assert_eq!(value["from"], "2025-01-01");
    assert_eq!(value["rows"][1]["key"]["from"], "2025-01-02");
    assert_eq!(value["rows"][1]["metrics"]["total"], 120);
    assert_eq!(value["sources"][1]["agent"], "opencode");
    assert_eq!(value["sources"][1]["reasons"][0], "unsafe_sqlite");
}

#[test]
fn divergent_copies_keep_only_the_common_prefix() {
    let source = Fixture::new();
    source.write("archived_sessions", FIXTURE);
    source.write(
        "sessions",
        &FIXTURE.replace("synthetic-response-2", "synthetic-response-alternate"),
    );
    let output = source.report(&[], 1);
    assert_eq!(output["sources"][0]["duplicates"], 1);
    assert_eq!(output["sources"][0]["excluded"], 2);
    assert_eq!(output["rows"].as_array().unwrap().len(), 1);
    assert_eq!(output["rows"][0]["metrics"]["total"], 120);
}

#[path = "daily/opencode.rs"]
mod opencode;

#[path = "daily/reports.rs"]
mod reports;

#[path = "daily/chart.rs"]
mod chart;

#[test]
fn incomplete_cumulative_vectors_preserve_increments_with_partial_coverage() {
    let source = Fixture::new();
    for missing in [
        &["thread_token_usage"][..],
        &["turn_token_usage"],
        &["total_token_usage"],
        &["thread_token_usage", "total_token_usage"],
    ] {
        let mut data = String::new();
        for line in FIXTURE.lines() {
            let mut row: Value = serde_json::from_str(line).unwrap();
            for key in missing {
                let parent = if *key == "total_token_usage" {
                    &mut row["payload"]["info"]
                } else {
                    &mut row["payload"]
                };
                if let Some(vector) = parent.get_mut(key) {
                    vector.as_object_mut().unwrap().remove("output_tokens");
                }
            }
            data.push_str(&format!("{row}\n"));
        }
        source.write("sessions", &data);
        let r = source.report(&["--from", "2025-01-01", "--to", "2025-01-01"], 1);
        assert_eq!(
            r["sources"][0]["reasons"],
            serde_json::json!(["incomplete_record"])
        );
        assert_eq!(r["rows"][0]["coverage"], "partial");
        assert_eq!(r["rows"][0]["metrics"]["total"], 120);
    }
}

#[test]
fn bad_session_metadata_stops_at_the_verified_prefix() {
    let source = Fixture::new();
    for (payload, reason, invalid) in [
        (r#"{"id":123}"#, "invalid_record", 1),
        (r#"{"id":"other"}"#, "identity_conflict", 0),
    ] {
        let boundary = format!("{{\"type\":\"session_meta\",\"payload\":{payload}}}\n");
        let tail = FIXTURE.replace("synthetic-model", "other");
        source.write("sessions", &format!("{FIXTURE}{boundary}{tail}"));
        let r = source.report(&[], 1);
        assert_eq!(r["sources"][0]["reasons"], serde_json::json!([reason]));
        assert_eq!(r["sources"][0]["invalid"], invalid);
        assert_eq!(r["sources"][0]["duplicates"], 0);
        assert_eq!(r["rows"][0]["metrics"]["total"], 120);
        assert_eq!(r["rows"][2]["metrics"]["total"], 0);
        source.write("sessions", &format!("{boundary}{FIXTURE}"));
        assert_eq!(source.report(&[], 1)["rows"], serde_json::json!([]));
    }
}

#[test]
fn discovery_preserves_directory_times() {
    let source = Fixture::new();
    source.write("sessions/2025", FIXTURE);
    source.write("archived_sessions", FIXTURE);
    let dirs = ["", "sessions", "sessions/2025", "archived_sessions"];
    for dir in dirs {
        fs::File::open(source.0.join(dir))
            .unwrap()
            .set_times(fs::FileTimes::new().set_accessed(std::time::UNIX_EPOCH))
            .unwrap();
    }
    let times = || {
        dirs.map(|dir| {
            let meta = fs::metadata(source.0.join(dir)).unwrap();
            (
                meta.atime(),
                meta.atime_nsec(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        })
    };
    let before = times();
    assert_eq!(source.report(&[], 1)["sources"][0]["coverage"], "complete");
    assert_eq!(times(), before);
}

#[test]
fn rollout_line_limit_includes_events_and_allows_exact_eof() {
    use std::fmt::Write;
    let source = Fixture::new();
    let remaining = 100_000 - FIXTURE.lines().count();
    let exact = format!(
        "{FIXTURE}{}",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"noop\"}}\n".repeat(remaining)
    );
    source.write("sessions", &exact);
    assert_eq!(source.report(&[], 1)["sources"][0]["coverage"], "complete");
    source.write("sessions", &format!("{exact}broken\n"));
    assert_eq!(
        source.report(&[], 1)["sources"][0]["reasons"],
        serde_json::json!(["incomplete_record"])
    );
    let mut over = String::from(FIXTURE);
    for id in 0..remaining {
        writeln!(
            over,
            r#"{{"type":"event_msg","payload":{{"type":"task_started","turn_id":"{id}"}}}}"#
        )
        .unwrap();
    }
    over.push_str("broken\n");
    source.write("sessions", &over);
    let r = source.report(&[], 1);
    assert_eq!(r["sources"][0]["invalid"], 0);
    assert_eq!(
        r["sources"][0]["reasons"],
        serde_json::json!(["incomplete_record"])
    );
    assert_eq!(r["rows"][0]["metrics"]["total"], 120);
}

#[path = "daily/overview.rs"]
mod overview;

#[path = "daily/remote.rs"]
mod remote;

fn test_uuid(n: u64) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn counts(input: u64, output: u64, cached: u64, reasoning: u64) -> Value {
    serde_json::json!({
        "input_tokens": input,
        "output_tokens": output,
        "cached_input_tokens": cached,
        "cache_write_input_tokens": 0,
        "reasoning_output_tokens": reasoning,
        "total_tokens": input + output
    })
}

fn meta_line(ts: &str, payload: Value) -> String {
    format!(
        "{}\n",
        serde_json::json!({"timestamp": ts, "type": "session_meta", "payload": payload})
    )
}

#[allow(clippy::too_many_arguments)]
fn record_line(
    ts: &str,
    thread: &str,
    session: &str,
    turn: &str,
    root_turn: &str,
    response: &str,
    usage: &Value,
    turn_usage: &Value,
    thread_usage: &Value,
) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "timestamp": ts,
            "type": "token_usage_record",
            "payload": {
                "thread_id": thread,
                "session_id": session,
                "turn_id": turn,
                "root_turn_id": root_turn,
                "response_id": response,
                "model": "synthetic-model",
                "usage": usage,
                "turn_token_usage": turn_usage,
                "thread_token_usage": thread_usage
            }
        })
    )
}

fn token_count_line(ts: &str, total: &Value, last: &Value) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "timestamp": ts,
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": total,
                    "last_token_usage": last,
                    "last_usage_includes_reasoning": true
                }
            }
        })
    )
}

#[test]
fn canonical_subagent_and_guardian_identities_are_accepted() {
    let source = Fixture::new();
    let parent = test_uuid(100);
    let guardian = test_uuid(101);
    let child = test_uuid(102);
    let legacy_child = test_uuid(103);

    let usage = counts(7, 3, 0, 2);
    let guardian_data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": guardian,
                "session_id": parent,
                "parent_thread_id": parent,
                "model_provider": "synthetic-provider",
                "thread_source": "guardian_review",
                "source": {"subagent": {"other": "guardian"}}
            }),
        ),
        record_line(
            "2025-01-01T00:01:00.000Z",
            &guardian,
            &parent,
            "guardian-turn",
            "parent-root-turn",
            "guardian-response",
            &usage,
            &usage,
            &usage,
        ),
        token_count_line("2025-01-01T00:01:01.000Z", &usage, &usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{guardian}.jsonl"),
        &guardian_data,
    );

    let child_usage = counts(3, 1, 0, 0);
    let child_data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": child,
                "session_id": parent,
                "parent_thread_id": parent,
                "model_provider": "synthetic-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:02:00.000Z",
            &child,
            &parent,
            "child-turn",
            "child-turn",
            "child-response",
            &child_usage,
            &child_usage,
            &child_usage,
        ),
        token_count_line("2025-01-01T00:02:01.000Z", &child_usage, &child_usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{child}.jsonl"),
        &child_data,
    );

    let legacy_usage = counts(4, 1, 0, 0);
    let legacy_data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": legacy_child,
                "model_provider": "synthetic-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:03:00.000Z",
            &legacy_child,
            &legacy_child,
            "legacy-turn",
            "parent-root-turn",
            "legacy-response",
            &legacy_usage,
            &legacy_usage,
            &legacy_usage,
        ),
        token_count_line("2025-01-01T00:03:01.000Z", &legacy_usage, &legacy_usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{legacy_child}.jsonl"),
        &legacy_data,
    );

    let output = source.report(&[], 0);
    assert_eq!(output["sources"][0]["reasons"], serde_json::json!([]));
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 19);
    assert_eq!(output["rows"][0]["metrics"]["input"], 14);
    assert_eq!(output["rows"][0]["metrics"]["output"], 5);
}

#[test]
fn metadata_updates_and_copied_fork_metadata_are_distinguished() {
    let source = Fixture::new();
    let parent = test_uuid(200);
    let child = test_uuid(201);
    let parent_usage = counts(40, 4, 0, 1);
    let child_usage = counts(10, 2, 0, 1);
    let parent_data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": parent,
                "session_id": parent,
                "model_provider": "parent-provider"
            }),
        ),
        meta_line(
            "2025-01-01T00:05:00.000Z",
            serde_json::json!({
                "id": parent,
                "session_id": parent,
                "model_provider": "updated-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:10:00.000Z",
            &parent,
            &parent,
            "parent-turn",
            "parent-turn",
            "parent-response",
            &parent_usage,
            &parent_usage,
            &parent_usage,
        ),
        token_count_line("2025-01-01T00:10:01.000Z", &parent_usage, &parent_usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{parent}.jsonl"),
        &parent_data,
    );

    let child_data = [
        meta_line(
            "2025-01-01T01:00:00.000Z",
            serde_json::json!({
                "id": child,
                "session_id": child,
                "forked_from_id": parent,
                "model_provider": "child-provider"
            }),
        ),
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": parent,
                "session_id": parent,
                "model_provider": "parent-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:10:00.000Z",
            &parent,
            &parent,
            "parent-turn",
            "parent-turn",
            "parent-response",
            &parent_usage,
            &parent_usage,
            &parent_usage,
        ),
        token_count_line("2025-01-01T00:10:01.000Z", &parent_usage, &parent_usage),
        record_line(
            "2025-01-01T01:01:00.000Z",
            &child,
            &child,
            "child-turn",
            "child-turn",
            "child-response",
            &child_usage,
            &child_usage,
            &child_usage,
        ),
        token_count_line("2025-01-01T01:01:01.000Z", &child_usage, &child_usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T01-00-00-{child}.jsonl"),
        &child_data,
    );

    let output = source.run(&[
        "models",
        "--json",
        "--timezone",
        "utc",
        "--agent",
        "codex",
        "--to",
        "2025-01-03",
    ]);
    assert_eq!(output.status.code(), Some(0));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["sources"][0]["reasons"], serde_json::json!([]));
    assert_eq!(value["sources"][0]["excluded"], 0);
    assert_eq!(value["sources"][0]["duplicates"], 0);
    assert_eq!(value["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        value["rows"][0]["key"],
        serde_json::json!({"provider":"child-provider","model":"synthetic-model"})
    );
    assert_eq!(value["rows"][0]["metrics"]["total"], 12);
    assert_eq!(
        value["rows"][1]["key"],
        serde_json::json!({"provider":"updated-provider","model":"synthetic-model"})
    );
    assert_eq!(value["rows"][1]["metrics"]["total"], 44);
}

#[test]
fn rollout_id_suffixes_and_distinct_rollouts_for_one_thread_are_supported() {
    let source = Fixture::new();
    let thread = test_uuid(300);
    let rollout_a = test_uuid(301);
    let rollout_b = test_uuid(302);
    let first = counts(100, 20, 60, 5);
    let second = counts(10, 5, 0, 1);
    let first_data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:00:01.000Z",
            &thread,
            &thread,
            "turn-a",
            "turn-a",
            "response-a",
            &first,
            &first,
            &first,
        ),
        token_count_line("2025-01-01T00:00:02.000Z", &first, &first),
    ]
    .concat();
    let name_a = format!("rollout-2025-01-01T00-00-00-{thread}_{rollout_a}.jsonl");
    source.write_named("sessions/2025/01/01", &name_a, &first_data);
    source.write_named("archived_sessions", &name_a, &first_data);

    let second_data = [
        meta_line(
            "2025-01-02T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        record_line(
            "2025-01-02T00:00:01.000Z",
            &thread,
            &thread,
            "turn-b",
            "turn-b",
            "response-b",
            &second,
            &second,
            &second,
        ),
        token_count_line("2025-01-02T00:00:02.000Z", &second, &second),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/02",
        &format!("rollout-2025-01-02T00-00-00-{thread}_{rollout_b}.jsonl"),
        &second_data,
    );

    let output = source.report(&[], 0);
    assert_eq!(output["sources"][0]["reasons"], serde_json::json!([]));
    assert_eq!(output["sources"][0]["duplicates"], 1);
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 120);
    assert_eq!(output["rows"][1]["metrics"]["total"], 15);
}

#[test]
fn legacy_token_count_recovery_verifies_advances_and_deduplicates_rollouts() {
    let source = Fixture::new();
    let thread = test_uuid(400);
    let first = counts(10, 1, 0, 0);
    let second = counts(5, 2, 0, 0);
    let total = counts(15, 3, 0, 0);
    let data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        token_count_line("2025-01-01T00:00:01.000Z", &first, &first),
        token_count_line("2025-01-01T00:00:01.000Z", &first, &first),
        token_count_line("2025-01-01T00:00:02.000Z", &total, &second),
    ]
    .concat();
    let name = format!("rollout-2025-01-01T00-00-00-{thread}.jsonl");
    source.write_named("sessions/2025/01/01", &name, &data);
    source.write_named("archived_sessions", &name, &data);

    let output = source.report(&[], 0);
    assert_eq!(output["sources"][0]["reasons"], serde_json::json!([]));
    assert_eq!(output["sources"][0]["duplicates"], 2);
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 18);
    assert_eq!(output["rows"][0]["metrics"]["input"], 15);
    assert_eq!(output["rows"][0]["metrics"]["output"], 3);
}

#[test]
fn legacy_token_count_recovery_skips_ambiguous_advances() {
    let source = Fixture::new();
    let thread = test_uuid(410);
    let first = counts(10, 0, 0, 0);
    let skipped = counts(5, 0, 0, 0);
    let jump = counts(25, 0, 0, 0);
    let last = counts(3, 0, 0, 0);
    let final_total = counts(28, 0, 0, 0);
    let data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        token_count_line("2025-01-01T00:00:01.000Z", &first, &first),
        token_count_line("2025-01-01T00:00:02.000Z", &jump, &skipped),
        token_count_line("2025-01-01T00:00:03.000Z", &final_total, &last),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{thread}.jsonl"),
        &data,
    );
    let output = source.report(&[], 1);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["counter_mismatch"])
    );
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 13);
}

#[test]
fn mixed_legacy_events_and_modern_records_do_not_double_count() {
    let source = Fixture::new();
    let thread = test_uuid(420);
    let legacy_usage = counts(10, 1, 0, 0);
    let modern_usage = counts(5, 2, 0, 0);
    let combined = counts(15, 3, 0, 0);
    let data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        token_count_line("2025-01-01T00:00:01.000Z", &legacy_usage, &legacy_usage),
        record_line(
            "2025-01-01T00:01:00.000Z",
            &thread,
            &thread,
            "modern-turn",
            "modern-turn",
            "modern-response",
            &modern_usage,
            &modern_usage,
            &combined,
        ),
        token_count_line("2025-01-01T00:01:01.000Z", &combined, &modern_usage),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{thread}.jsonl"),
        &data,
    );
    let output = source.report(&[], 0);
    assert_eq!(output["sources"][0]["reasons"], serde_json::json!([]));
    assert_eq!(output["sources"][0]["excluded"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 18);
}

#[test]
fn compaction_checkpoints_and_missing_identities_are_not_counted() {
    let source = Fixture::new();
    let thread = test_uuid(500);
    let usage = counts(20, 5, 0, 1);
    let record_payload = serde_json::json!({
        "thread_id": thread,
        "session_id": thread,
        "turn_id": "turn-1",
        "root_turn_id": "turn-1",
        "response_id": "response-1",
        "model": "synthetic-model",
        "usage": usage,
        "turn_token_usage": usage,
        "thread_token_usage": usage
    });
    let compacted = format!(
        "{}\n",
        serde_json::json!({
            "timestamp": "2025-01-01T00:00:02.000Z",
            "type": "compacted",
            "payload": {"latest_token_usage_record": record_payload}
        })
    );
    let missing_response = format!(
        "{}\n",
        serde_json::json!({
            "timestamp": "2025-01-01T00:00:03.000Z",
            "type": "token_usage_record",
            "payload": {
                "thread_id": thread,
                "session_id": thread,
                "turn_id": "turn-missing-response",
                "root_turn_id": "turn-missing-response",
                "usage": counts(9, 0, 0, 0),
                "turn_token_usage": counts(9, 0, 0, 0),
                "thread_token_usage": counts(29, 5, 0, 1)
            }
        })
    );
    let missing_turn = format!(
        "{}\n",
        serde_json::json!({
            "timestamp": "2025-01-01T00:00:04.000Z",
            "type": "token_usage_record",
            "payload": {
                "thread_id": thread,
                "session_id": thread,
                "root_turn_id": "turn-missing-turn",
                "response_id": "response-missing-turn",
                "usage": counts(7, 0, 0, 0),
                "turn_token_usage": counts(7, 0, 0, 0),
                "thread_token_usage": counts(36, 5, 0, 1)
            }
        })
    );
    let data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        record_line(
            "2025-01-01T00:00:01.000Z",
            &thread,
            &thread,
            "turn-1",
            "turn-1",
            "response-1",
            &usage,
            &usage,
            &usage,
        ),
        token_count_line("2025-01-01T00:00:01.500Z", &usage, &usage),
        compacted,
        missing_response,
        missing_turn,
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{thread}.jsonl"),
        &data,
    );
    let output = source.report(&[], 1);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["missing_identity"])
    );
    assert_eq!(output["sources"][0]["excluded"], 2);
    assert_eq!(output["sources"][0]["duplicates"], 0);
    assert_eq!(output["rows"][0]["metrics"]["total"], 25);
}

#[test]
fn legacy_token_count_rollouts_without_newer_breakdowns_still_recover() {
    let source = Fixture::new();
    let thread = test_uuid(600);
    let first = serde_json::json!({
        "input_tokens": 10,
        "output_tokens": 2,
        "cached_input_tokens": 3,
        "reasoning_output_tokens": 1,
        "total_tokens": 12
    });
    let second = serde_json::json!({
        "input_tokens": 5,
        "output_tokens": 2,
        "cached_input_tokens": 0,
        "reasoning_output_tokens": 0,
        "total_tokens": 7
    });
    let total = serde_json::json!({
        "input_tokens": 15,
        "output_tokens": 4,
        "cached_input_tokens": 3,
        "reasoning_output_tokens": 1,
        "total_tokens": 19
    });
    let event = |ts: &str, total: &Value, last: &Value| {
        format!(
            "{}\n",
            serde_json::json!({
                "timestamp": ts,
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": total,
                        "last_token_usage": last
                    }
                }
            })
        )
    };
    let data = [
        meta_line(
            "2025-01-01T00:00:00.000Z",
            serde_json::json!({
                "id": thread,
                "session_id": thread,
                "model_provider": "synthetic-provider"
            }),
        ),
        event("2025-01-01T00:00:01.000Z", &first, &first),
        event("2025-01-01T00:00:02.000Z", &total, &second),
    ]
    .concat();
    source.write_named(
        "sessions/2025/01/01",
        &format!("rollout-2025-01-01T00-00-00-{thread}.jsonl"),
        &data,
    );
    let output = source.report(&[], 1);
    assert_eq!(
        output["sources"][0]["reasons"],
        serde_json::json!(["incomplete_record"])
    );
    assert_eq!(output["rows"][0]["metrics"]["total"], 19);
    assert!(output["rows"][0]["metrics"]["cache_write"].is_null());
}
