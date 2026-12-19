mod readonly;

use std::collections::{BTreeMap, BTreeSet};

use chrono::DateTime;
use rusqlite::{Connection, Statement};
use serde::Deserialize;

use super::{MAX_RECORDS, label};
use crate::usage::{Agent, Increment, Metrics, Overflow, ScanStatus, UsageRecord, sum};

const SESSIONS: &str = "
    SELECT id, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read,
           tokens_cache_write, count(*)
    FROM session_v2 GROUP BY id ORDER BY id COLLATE BINARY";

// Keep JSON integer literals intact, including values above SQLite's signed range.
const MESSAGE_PROJECTION: &str = "
    SELECT m.id, CASE WHEN json_valid(m.data) THEN json_object(
        'completed', m.data -> '$.time.completed',
        'provider', m.data -> '$.model.providerID',
        'model', m.data -> '$.model.id',
        'response', m.data -> '$.native.responseId',
        'tokens', json_array(m.data -> '$.tokens.input', m.data -> '$.tokens.output',
                             m.data -> '$.tokens.reasoning', m.data -> '$.tokens.cache.read',
                             m.data -> '$.tokens.cache.write'))
    END";

fn messages_sql(exclude_inherited_forks: bool) -> String {
    if exclude_inherited_forks {
        format!(
            "{MESSAGE_PROJECTION}
            FROM session_message m JOIN session_v2 s ON s.id = m.session_id
            WHERE m.session_id = ?1 AND m.type = 'assistant'
              AND (s.fork_session_id IS NULL OR m.time_created >= s.time_created)"
        )
    } else {
        format!(
            "{MESSAGE_PROJECTION}
            FROM session_message m
            WHERE m.session_id = ?1 AND m.type = 'assistant'"
        )
    }
}

fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool, Failure> {
    let sql = match table {
        "session_v2" => "SELECT count(*) FROM pragma_table_info('session_v2') WHERE name = ?1",
        "session_message" => {
            "SELECT count(*) FROM pragma_table_info('session_message') WHERE name = ?1"
        }
        _ => return Ok(false),
    };
    let count: i64 = db.query_row(sql, [column], |row| row.get(0))?;
    Ok(count == 1)
}

#[derive(Deserialize, Eq, PartialEq)]
struct Message {
    completed: Option<i64>,
    provider: Option<String>,
    model: Option<String>,
    response: Option<String>,
    tokens: Counters,
}

type Counters = [Option<u64>; 5];

fn normalize(
    [input, output, reasoning, cached_input, cache_write]: Counters,
) -> Result<Metrics, Overflow> {
    let input = sum(sum(input, cached_input)?, cache_write)?;
    let output = sum(output, reasoning)?;
    Ok(Metrics {
        input,
        output,
        cached_input,
        cache_write,
        reasoning,
        reported_total: None,
        total: sum(input, output)?,
    })
}

#[derive(Debug)]
enum Failure {
    Schema,
    Read,
    Overflow,
}

impl From<rusqlite::Error> for Failure {
    fn from(_: rusqlite::Error) -> Self {
        Self::Read
    }
}

impl From<Overflow> for Failure {
    fn from(_: Overflow) -> Self {
        Self::Overflow
    }
}

fn session(
    query: &mut Statement<'_>,
    key: String,
    mut difference: Counters,
    status: &mut ScanStatus,
    emit: &mut impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<bool, Failure> {
    let mut messages = BTreeMap::new();
    let mut conflicts = BTreeSet::new();
    let mut responses = BTreeMap::<String, String>::new();
    let mut comparable = true;
    let mut rows = query.query([&key])?;
    let mut remaining = MAX_RECORDS;
    let mut omitted = false;
    while let Some(row) = rows.next()? {
        // Keep checking the tail for collisions without retaining new identities.
        let retain = remaining > 0;
        if retain {
            remaining -= 1;
        } else {
            status.reasons.insert("incomplete_record");
        }
        let Some(id) = row.get::<_, String>(0).ok().filter(|s| !s.is_empty()) else {
            status.exclude("missing_identity");
            comparable = false;
            continue;
        };
        let Some(message) = row
            .get_ref(1)?
            .as_str()
            .ok()
            .and_then(|json| serde_json::from_str::<Message>(json).ok())
        else {
            status.invalid();
            if retain || messages.contains_key(&id) {
                conflicts.insert(id);
            }
            comparable = false;
            continue;
        };
        if let Some(response) = message.response.as_ref().filter(|s| !s.is_empty()) {
            if let Some(previous) = responses.get(response) {
                if previous != &id {
                    conflicts.insert(previous.clone());
                    if retain || messages.contains_key(&id) {
                        conflicts.insert(id.clone());
                    }
                    status.reasons.insert("identity_conflict");
                }
            } else if retain {
                responses.insert(response.clone(), id.clone());
            }
        }
        if let Some(previous) = messages.get(&id) {
            if previous == &message {
                status.duplicates += 1;
            } else {
                conflicts.insert(id);
                status.exclude("identity_conflict");
            }
        } else if retain {
            messages.insert(id, message);
        } else {
            status.exclude("incomplete_record");
            omitted = true;
        }
    }

    let mut accepted = false;
    for (id, message) in messages {
        if conflicts.contains(&id) {
            status.exclude("identity_conflict");
            comparable = false;
            continue;
        }
        let Some(occurred_at) = message.completed.and_then(DateTime::from_timestamp_millis) else {
            status.exclude("missing_time");
            comparable = false;
            continue;
        };
        if message.tokens.iter().all(Option::is_none) {
            status.exclude("incomplete_record");
            comparable = false;
            continue;
        }
        for (remaining, used) in difference.iter_mut().zip(message.tokens) {
            *remaining = remaining.zip(used).and_then(|(a, b)| a.checked_sub(b));
        }
        let metrics = normalize(message.tokens)?;
        if metrics.total.is_none() {
            status.reasons.insert("incomplete_record");
        }
        emit(UsageRecord::Increment(Increment {
            agent: Agent::OpenCode,
            session_key: key.clone(),
            event_key: id,
            occurred_at,
            day: None,
            provider: label(&message.provider, status),
            model: label(&message.model, status),
            metrics,
        }))?;
        accepted = true;
    }

    if !comparable || difference.contains(&None) {
        status.reasons.insert("counter_mismatch");
    } else if !omitted && difference != [Some(0); 5] {
        emit(UsageRecord::Unattributed {
            agent: Agent::OpenCode,
            session_key: key,
            metrics: normalize(difference)?,
        })?;
        status.reasons.insert("session_residual");
        accepted = true;
    }
    Ok(accepted)
}

fn read(
    db: &Connection,
    status: &mut ScanStatus,
    accepted: &mut bool,
    mut emit: impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<(), Failure> {
    let tables: i64 = db.query_row(
        "SELECT count(*) FROM pragma_table_list
        WHERE schema='main' AND type='table' AND name IN ('session_v2','session_message')",
        [],
        |r| r.get(0),
    )?;
    if tables != 2 {
        return Err(Failure::Schema);
    }
    let fork_filter = if has_column(db, "session_v2", "fork_session_id")? {
        if !has_column(db, "session_v2", "time_created")?
            || !has_column(db, "session_message", "time_created")?
        {
            return Err(Failure::Schema);
        }
        true
    } else {
        false
    };
    let mut sessions = db.prepare(SESSIONS).map_err(|_| Failure::Schema)?;
    let message_sql = messages_sql(fork_filter);
    let mut messages = db.prepare(&message_sql).map_err(|_| Failure::Schema)?;
    let orphans: i64 = db.query_row(
        "SELECT count(*) FROM session_message m
        WHERE type='assistant' AND NOT EXISTS (SELECT 1 FROM session_v2 s WHERE s.id=m.session_id)",
        [],
        |r| r.get(0),
    )?;
    if orphans != 0 {
        status.excluded = orphans as u64;
        status.reasons.insert("missing_identity");
    }
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        let Some(key) = row.get::<_, String>(0).ok().filter(|s| !s.is_empty()) else {
            status.exclude("missing_identity");
            continue;
        };
        if row.get::<_, i64>(6)? != 1 {
            status.exclude("identity_conflict");
            continue;
        }
        let counters = std::array::from_fn(|i| {
            row.get::<_, i64>(i + 1)
                .ok()
                .and_then(|v| v.try_into().ok())
        });
        *accepted |= session(&mut messages, key, counters, status, &mut emit)?;
    }
    Ok(())
}

pub fn scan(
    mut emit: impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<ScanStatus, Overflow> {
    for _ in 0..4 {
        let Some(snapshot) = readonly::connect() else {
            continue;
        };
        let mut status = ScanStatus::new(Agent::OpenCode);
        let mut accepted = false;
        let result = if snapshot.is_immutable() {
            let mut pending = Vec::new();
            let result = read(
                snapshot.connection(),
                &mut status,
                &mut accepted,
                |record| {
                    pending.push(record);
                    Ok(())
                },
            );
            if !snapshot.stable() {
                continue;
            }
            for record in pending {
                emit(record)?;
            }
            result
        } else {
            read(snapshot.connection(), &mut status, &mut accepted, &mut emit)
        };
        if let Err(error) = result {
            status.reasons.insert(match error {
                Failure::Overflow => return Err(Overflow),
                Failure::Schema => "unsupported_schema",
                Failure::Read => "read_error",
            });
        }
        return Ok(status.finish(accepted));
    }
    let mut status = ScanStatus::new(Agent::OpenCode);
    status.reasons.insert("unsafe_sqlite");
    Ok(status.finish(false))
}
