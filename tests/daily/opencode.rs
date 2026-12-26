use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, symlink},
    process::Stdio,
    thread,
};

use rusqlite::Connection;
use serde_json::json;

use super::{FIXTURE, Fixture};

const AGENT: &[&str] = &["--agent", "opencode"];

pub(super) fn database(fixture: &Fixture) -> Connection {
    let db = Connection::open(fixture.0.join("opencode.db")).unwrap();
    // Leave message IDs unconstrained so we can exercise conflicting projections.
    db.execute_batch(r#"
        PRAGMA journal_mode=WAL;
        PRAGMA wal_autocheckpoint=0;
        CREATE TABLE session_v2(id TEXT PRIMARY KEY, version TEXT, tokens_input INTEGER,
            tokens_output INTEGER, tokens_reasoning INTEGER, tokens_cache_read INTEGER, tokens_cache_write INTEGER);
        CREATE TABLE session_message(id TEXT, session_id TEXT, type TEXT, data TEXT);
        CREATE TABLE session_part(message_id TEXT);
        CREATE TABLE event(data TEXT);
        PRAGMA wal_checkpoint(TRUNCATE);
        BEGIN;
        INSERT INTO session_v2 VALUES ('SYNTHETIC_PRIVATE_SENTINEL','2.5.1',10,3,2,7,1);
        INSERT INTO session_message VALUES ('synthetic-response','SYNTHETIC_PRIVATE_SENTINEL','assistant',
            '{"time":{"completed":1735689600000},"native":{"responseId":"synthetic-response"},
              "model":{"id":"example","providerID":"test"},"text":"SYNTHETIC_PRIVATE_SENTINEL",
              "tokens":{"input":10,"output":3,"reasoning":2,"cache":{"read":7,"write":1}}}');
        INSERT INTO session_message SELECT 'user',session_id,'user',data FROM session_message;
        INSERT INTO session_part VALUES ('synthetic-response'),('synthetic-response');
        INSERT INTO event SELECT data FROM session_message;
        COMMIT;
    "#).unwrap();
    db
}

#[derive(Debug, PartialEq)]
pub(super) struct Fingerprint {
    bytes: Vec<u8>,
    inode: u64,
    mode: u32,
    times: [i64; 6],
}

pub(super) fn snapshot(f: &Fixture) -> BTreeMap<String, Fingerprint> {
    fs::read_dir(&f.0)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let mut bytes = vec![];
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOATIME)
                .open(&path)
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            let m = path.metadata().unwrap();
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                Fingerprint {
                    bytes,
                    inode: m.ino(),
                    mode: m.mode(),
                    times: [
                        m.atime(),
                        m.atime_nsec(),
                        m.mtime(),
                        m.mtime_nsec(),
                        m.ctime(),
                        m.ctime_nsec(),
                    ],
                },
            )
        })
        .collect()
}

#[test]
fn wal_commit_is_visible_pending_write_is_not_and_source_is_unchanged() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch("BEGIN; UPDATE session_v2 SET tokens_input=467, tokens_output=10;")
        .unwrap();
    let before = snapshot(&f);
    assert!(before["opencode.db-wal"].bytes.len() > 32);
    let r = f.daily(AGENT, 0);
    assert_eq!(snapshot(&f), before);
    assert_eq!(
        r["rows"][0]["metrics"],
        json!({
            "input":18,"output":5,"cached_input":7,"cache_write":1,
            "reasoning":2,"reported_total":null,"total":23
        })
    );
    assert_eq!(r["unattributed"], json!([]));
    db.execute_batch("COMMIT").unwrap();
    let before = snapshot(&f);
    let r = f.daily(AGENT, 1);
    assert_eq!(snapshot(&f), before);
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    assert_eq!(r["rows"][0]["coverage"], "partial");
    assert_eq!(
        r["unattributed"],
        json!([{
            "agent":"opencode","session":"s1","reason":"session_residual",
            "metrics":{"input":457,"output":7,"cached_input":0,"cache_write":0,
                       "reasoning":0,"reported_total":null,"total":464}
        }])
    );
    let empty = f.daily(&["--agent", "opencode", "--from", "2025-01-02"], 1);
    assert_eq!(empty["rows"], json!([]));
    assert_eq!(empty["unattributed"], r["unattributed"]);
    let out = f.run(&[
        "daily",
        "--agent",
        "opencode",
        "--from",
        "2025-01-01",
        "--to",
        "2025-01-03",
        "--verbose",
    ]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("whole scan") && text.contains("464 tokens"));
    assert!(!text.contains("SYNTHETIC_PRIVATE_SENTINEL") && out.stderr.is_empty());
}

#[test]
fn missing_sidecars_and_symlinks_fail_closed() {
    let f = Fixture::new();
    let _writer = database(&f);
    for suffix in ["-wal", "-shm"] {
        let pair = Fixture::new();
        for ext in ["", suffix] {
            let name = format!("opencode.db{ext}");
            fs::copy(f.0.join(&name), pair.0.join(name)).unwrap();
        }
        let before = snapshot(&pair);
        let r = pair.daily(AGENT, 1);
        assert_eq!(r["sources"][0]["reasons"], json!(["unsafe_sqlite"]));
        assert_eq!(snapshot(&pair), before);
    }
    let link = Fixture::new();
    symlink(f.0.join("opencode.db"), link.0.join("opencode.db")).unwrap();
    assert_eq!(
        link.daily(AGENT, 1)["sources"][0]["reasons"],
        json!(["unsafe_sqlite"])
    );
}

#[test]
fn only_identical_message_replays_are_deduplicated() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "INSERT INTO session_message SELECT * FROM session_message WHERE type='assistant'",
    )
    .unwrap();
    let r = f.daily(AGENT, 0);
    assert_eq!(r["sources"][0]["duplicates"], 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    db.execute_batch("UPDATE session_message SET id='other' WHERE rowid=3")
        .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["excluded"], 2);
    assert_eq!(
        r["sources"][0]["reasons"],
        json!(["counter_mismatch", "identity_conflict"])
    );
    assert_eq!(r["rows"], json!([]));
    assert_eq!(r["unattributed"], json!([]));
    db.execute_batch("UPDATE session_message SET id='synthetic-response',data=json_set(data,'$.tokens.input',12) WHERE rowid=3").unwrap();
    assert_eq!(f.daily(AGENT, 1)["sources"][0]["excluded"], 2);
}

#[test]
fn missing_and_negative_components_cannot_be_offset_or_assigned_to_a_day() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch("UPDATE session_v2 SET tokens_output=2,tokens_input=50")
        .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["reasons"], json!(["counter_mismatch"]));
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    assert_eq!(r["unattributed"], json!([]));
    db.execute_batch(
        "UPDATE session_v2 SET tokens_output=NULL;
        UPDATE session_message SET data=json_remove(data,'$.tokens.cache.write')",
    )
    .unwrap();
    let r = f.daily(AGENT, 1);
    let m = &r["rows"][0]["metrics"];
    assert_eq!(m["output"], 5);
    assert!(m["input"].is_null() && m["total"].is_null() && m["cache_write"].is_null());
    assert_eq!(r["unattributed"], json!([]));
    assert_eq!(
        r["sources"][0]["reasons"],
        json!(["counter_mismatch", "incomplete_record"])
    );
}

#[test]
fn bad_data_cannot_become_a_residual_or_leak_into_errors() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch("UPDATE session_message SET data='SYNTHETIC_PRIVATE_SENTINEL'")
        .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["invalid"], 1);
    assert_eq!(r["unattributed"], json!([]));
    db.execute_batch("ALTER TABLE session_message RENAME COLUMN data TO other")
        .unwrap();
    assert_eq!(
        f.daily(AGENT, 1)["sources"][0]["reasons"],
        json!(["unsupported_schema"])
    );
}

#[test]
fn integer_overflow_is_fatal() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(r#"UPDATE session_message SET data=replace(data,'"input":10','"input":18446744073709551615')"#).unwrap();
    let r = f.run(&["daily", "--agent", "opencode", "--json"]);
    assert_eq!(r.status.code(), Some(3));
    assert!(r.stdout.is_empty());
}

#[test]
fn default_daily_combines_agents_and_respects_explicit_selection() {
    let f = Fixture::new();
    let db = database(&f);
    f.write("sessions", FIXTURE);
    let r = f.daily(&["--from", "2025-01-01", "--to", "2025-01-01"], 0);
    assert_eq!(r["sources"].as_array().unwrap().len(), 2);
    assert_eq!(r["rows"][0]["metrics"]["total"], 143);
    assert!(r["rows"][0]["metrics"]["reported_total"].is_null());
    assert_eq!(
        f.daily(&["--agent", "opencode", "--agent", "opencode"], 0)["rows"][0]["metrics"]["total"],
        23
    );
    db.execute_batch("UPDATE session_v2 SET tokens_input=11")
        .unwrap();
    assert_eq!(f.daily(&[], 1)["unattributed"][0]["session"], "s2");
    let codex = f.daily(
        &[
            "--agent",
            "codex",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-01",
        ],
        0,
    );
    assert_eq!(codex["unattributed"], json!([]));
    assert_eq!(codex["rows"][0]["metrics"]["total"], 120);
}

#[test]
fn reconcile_before_filtering_across_midnight_and_keep_session_labels_stable() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "
        INSERT INTO session_message SELECT 'later',session_id,type,
            json_set(data,'$.time.completed',1735776000000,'$.native.responseId','second')
            FROM session_message WHERE type='assistant';
        UPDATE session_v2 SET tokens_input=22,tokens_output=7,tokens_reasoning=7,
                              tokens_cache_read=18,tokens_cache_write=7;
        INSERT INTO session_v2 VALUES ('another','2.5.1',2,1,1,1,1);
    ",
    )
    .unwrap();
    let r = f.daily(&["--agent", "opencode", "--from", "2025-01-02"], 1);
    assert_eq!(r["rows"].as_array().unwrap().len(), 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    let residuals = &r["unattributed"];
    assert_eq!(residuals[0]["session"], "s1");
    assert_eq!(
        residuals[0]["metrics"],
        json!({
            "input":11,"output":4,"cached_input":4,"cache_write":5,
            "reasoning":3,"reported_total":null,"total":15
        })
    );
    assert_eq!(residuals[1]["session"], "s2");
    assert_eq!(residuals[1]["metrics"]["total"], 6);
}

#[test]
fn mixed_session_versions_use_record_shape_without_silently_accepting_incompatible_data() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "
        INSERT INTO session_v2 VALUES ('future-compatible','future',10,3,2,7,1);
        INSERT INTO session_message VALUES ('future-compatible-response','future-compatible','assistant',
            '{\"time\":{\"completed\":1735689600000},\"native\":{\"responseId\":\"future-compatible-response\"},
              \"model\":{\"id\":\"example\",\"providerID\":\"test\"},
              \"tokens\":{\"input\":10,\"output\":3,\"reasoning\":2,\"cache\":{\"read\":7,\"write\":1}}}');
    ",
    )
    .unwrap();
    let r = f.daily(AGENT, 0);
    assert_eq!(r["rows"][0]["metrics"]["total"], 46);
    assert_eq!(r["sources"][0]["reasons"], json!([]));
    assert_eq!(r["sources"][0]["coverage"], "complete");
    assert_eq!(r["unattributed"], json!([]));

    db.execute_batch(
        "
        INSERT INTO session_v2 VALUES ('future-moved-tokens','future',50,0,0,0,0);
        INSERT INTO session_message VALUES ('future-moved-response','future-moved-tokens','assistant',
            '{\"time\":{\"completed\":1735689600000},\"tokens\":{\"total\":50}}');
        INSERT INTO session_v2 VALUES ('future-bad-token-type','future',10,0,0,0,0);
        INSERT INTO session_message VALUES ('future-bad-response','future-bad-token-type','assistant',
            '{\"time\":{\"completed\":1735689600000},\"tokens\":{\"input\":\"not-an-integer\"}}');
    ",
    )
    .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 46);
    assert_eq!(r["sources"][0]["excluded"], 1);
    assert_eq!(r["sources"][0]["invalid"], 1);
    assert_eq!(
        r["sources"][0]["reasons"],
        json!(["counter_mismatch", "incomplete_record", "invalid_record"])
    );
    assert_eq!(r["unattributed"], json!([]));
}

#[test]
fn inherited_fork_messages_are_not_counted_or_reconciled() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        r#"
        ALTER TABLE session_v2 ADD COLUMN fork_session_id TEXT;
        ALTER TABLE session_v2 ADD COLUMN time_created INTEGER;
        ALTER TABLE session_message ADD COLUMN time_created INTEGER;
        UPDATE session_message SET time_created=1000;
        INSERT INTO session_v2(id,version,tokens_input,tokens_output,tokens_reasoning,
            tokens_cache_read,tokens_cache_write,fork_session_id,time_created)
        VALUES ('fork-new','2.6.4',2,1,0,0,0,'SYNTHETIC_PRIVATE_SENTINEL',2000),
               ('fork-inherited-only','future',0,0,0,0,0,'SYNTHETIC_PRIVATE_SENTINEL',2000);
        INSERT INTO session_message(id,session_id,type,data,time_created)
        SELECT 'fork-copy-1','fork-new',type,data,1000
        FROM session_message WHERE id='synthetic-response';
        INSERT INTO session_message(id,session_id,type,data,time_created)
        SELECT 'fork-copy-2','fork-inherited-only',type,data,1000
        FROM session_message WHERE id='synthetic-response';
        INSERT INTO session_message(id,session_id,type,data,time_created)
        VALUES ('fork-post','fork-new','assistant',
            '{"time":{"completed":1735689600000},"native":{"responseId":"fork-post"},
              "model":{"id":"example","providerID":"test"},"text":"SYNTHETIC_PRIVATE_SENTINEL",
              "tokens":{"input":2,"output":1,"reasoning":0,"cache":{"read":0,"write":0}}}',3000);
    "#,
    )
    .unwrap();
    let r = f.daily(AGENT, 0);
    assert_eq!(r["sources"][0]["reasons"], json!([]));
    assert_eq!(r["sources"][0]["coverage"], "complete");
    assert_eq!(r["sources"][0]["excluded"], 0);
    assert_eq!(r["rows"][0]["metrics"]["total"], 26);
    assert_eq!(r["unattributed"], json!([]));
}

#[test]
fn absent_time_and_invalid_counters_cannot_be_attributed() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch("UPDATE session_message SET data=json_remove(data,'$.time.completed')")
        .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(
        r["sources"][0]["reasons"],
        json!(["counter_mismatch", "missing_time"])
    );
    assert_eq!(r["unattributed"], json!([]));
    for raw in ["-1", "1.5", "true", "18446744073709551616"] {
        db.execute(
            "UPDATE session_message SET data=json_set(data,'$.tokens.input',json(?1))",
            [raw],
        )
        .unwrap();
        let r = f.daily(AGENT, 1);
        assert_eq!(r["sources"][0]["invalid"], 1);
        assert_eq!(r["unattributed"], json!([]));
    }
}

#[test]
fn over_limit_session_checks_late_duplicates_omissions_and_collisions() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "WITH RECURSIVE copies(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM copies WHERE n<100000)
         INSERT INTO session_message SELECT m.* FROM session_message m, copies WHERE m.rowid=1;",
    )
    .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["reasons"], json!(["incomplete_record"]));
    assert_eq!(r["sources"][0]["duplicates"], 100000);
    assert_eq!(r["sources"][0]["excluded"], 0);
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    assert_eq!(r["rows"][0]["coverage"], "partial");

    db.execute_batch(
        "INSERT INTO session_message SELECT 'new',session_id,type,
            json_set(data,'$.native.responseId','new') FROM session_message WHERE rowid=1;
         UPDATE session_v2 SET tokens_input=20;",
    )
    .unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["excluded"], 1);
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    assert_eq!(r["unattributed"], json!([]));

    db.execute_batch(
        "UPDATE session_message SET id='independent',data=json_set(data,'$.native.responseId','independent') WHERE rowid=3;
         UPDATE session_message SET id='second',data=json_set(data,'$.native.responseId','second') WHERE rowid=4;
         INSERT INTO session_message SELECT 'collision',session_id,type,data FROM session_message WHERE rowid=4;
         INSERT INTO session_message SELECT id,session_id,type,json_set(data,'$.tokens.input',12) FROM session_message WHERE rowid=1;",
    ).unwrap();
    let r = f.daily(AGENT, 1);
    assert_eq!(r["sources"][0]["duplicates"], 99998);
    assert_eq!(r["sources"][0]["excluded"], 5);
    assert_eq!(
        r["sources"][0]["reasons"],
        json!(["counter_mismatch", "identity_conflict", "incomplete_record"])
    );
    assert_eq!(r["rows"][0]["metrics"]["total"], 23);
    assert_eq!(r["unattributed"], json!([]));
}

#[test]
fn closed_wal_database_without_sidecars_is_readable_and_stays_untouched() {
    let f = Fixture::new();
    drop(database(&f));
    let before = snapshot(&f);
    assert_eq!(before.len(), 1);
    let r = f.daily(AGENT, 0);
    assert_eq!(
        r["rows"][0]["metrics"],
        json!({
            "input":18,"output":5,"cached_input":7,"cache_write":1,
            "reasoning":2,"reported_total":null,"total":23
        })
    );
    assert_eq!(r["unattributed"], json!([]));
    assert_eq!(r["sources"][0]["reasons"], json!([]));
    assert_eq!(snapshot(&f), before);
}

#[test]
fn concurrent_database_startup_retries_to_a_consistent_snapshot() {
    let f = Fixture::new();
    let db = database(&f);
    db.execute_batch(
        "WITH RECURSIVE copies(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM copies WHERE n<20000)
         INSERT INTO session_message
         SELECT m.id || '-' || n, m.session_id, m.type,
                json_set(m.data, '$.native.responseId', m.id || '-' || n,
                    '$.tokens.input',0, '$.tokens.output',0, '$.tokens.reasoning',0,
                    '$.tokens.cache.read',0, '$.tokens.cache.write',0)
         FROM session_message m, copies WHERE m.rowid=1;",
    )
    .unwrap();
    drop(db);
    assert_eq!(snapshot(&f).len(), 1);

    let child = f
        .command()
        .args([
            "daily",
            "--json",
            "--timezone",
            "utc",
            "--from",
            "2025-01-01",
            "--to",
            "2025-01-01",
        ])
        .args(AGENT)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let writer = thread::spawn({
        let path = f.0.join("opencode.db");
        move || {
            let db = Connection::open(path).unwrap();
            db.execute_batch(
                "BEGIN IMMEDIATE;
                 UPDATE session_v2 SET tokens_input=20, tokens_output=6,
                     tokens_reasoning=4, tokens_cache_read=14, tokens_cache_write=2;
                 UPDATE session_message SET data=json_set(data,
                     '$.tokens.input',20, '$.tokens.output',6, '$.tokens.reasoning',4,
                     '$.tokens.cache.read',14, '$.tokens.cache.write',2)
                 WHERE id='synthetic-response' AND type='assistant';
                 COMMIT;",
            )
            .unwrap();
        }
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    let r: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.stderr.is_empty());
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(r["sources"][0]["reasons"], json!([]));
    assert_eq!(r["unattributed"], json!([]));
    assert!(matches!(
        r["rows"][0]["metrics"]["total"].as_u64(),
        Some(23 | 46)
    ));
}
