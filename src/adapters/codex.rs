use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CStr, OsStr},
    fs::{self, File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{MAX_RECORDS, label};
use crate::usage::{Agent, Increment, Metrics, Overflow, ScanStatus, UsageRecord, sum};

const MAX_LINE: u64 = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct Counts {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    reasoning_output_tokens: Option<u64>,
    total_tokens: Option<u64>,
}

impl Counts {
    const ZERO: Self = Self {
        input_tokens: Some(0),
        output_tokens: Some(0),
        cached_input_tokens: Some(0),
        cache_write_input_tokens: Some(0),
        reasoning_output_tokens: Some(0),
        total_tokens: Some(0),
    };

    fn values(self) -> [Option<u64>; 6] {
        [
            self.input_tokens,
            self.output_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.reasoning_output_tokens,
            self.total_tokens,
        ]
    }

    fn complete(self) -> bool {
        !self.values().contains(&None)
    }

    fn agrees_with(self, other: Self) -> bool {
        self.values()
            .into_iter()
            .zip(other.values())
            .all(|(a, b)| a.zip(b).is_none_or(|(a, b)| a == b))
    }

    fn accepts(self, previous: Self, increment: Self) -> bool {
        self.values()
            .into_iter()
            .zip(previous.values())
            .zip(increment.values())
            .all(
                |((current, previous), increment)| match (current, previous, increment) {
                    (Some(c), Some(p), Some(i)) => c.checked_sub(p) == Some(i),
                    (Some(c), Some(p), None) => c >= p,
                    _ => true,
                },
            )
    }

    fn checked_add(self, other: Self) -> Result<Self, Overflow> {
        Ok(Self {
            input_tokens: sum(self.input_tokens, other.input_tokens)?,
            output_tokens: sum(self.output_tokens, other.output_tokens)?,
            cached_input_tokens: sum(self.cached_input_tokens, other.cached_input_tokens)?,
            cache_write_input_tokens: sum(
                self.cache_write_input_tokens,
                other.cache_write_input_tokens,
            )?,
            reasoning_output_tokens: sum(
                self.reasoning_output_tokens,
                other.reasoning_output_tokens,
            )?,
            total_tokens: sum(self.total_tokens, other.total_tokens)?,
        })
    }

    fn at_least_known(self, other: Self) -> bool {
        self.values()
            .into_iter()
            .zip(other.values())
            .all(|(a, b)| match (a, b) {
                (Some(a), Some(b)) => a >= b,
                _ => true,
            })
    }

    fn has_inclusive_counts(self) -> bool {
        self.input_tokens.is_some() && self.output_tokens.is_some()
    }

    fn normalize(self, status: &mut ScanStatus) -> Result<Option<Metrics>, Overflow> {
        let total = sum(self.input_tokens, self.output_tokens)?;
        if self
            .cached_input_tokens
            .zip(self.input_tokens)
            .is_some_and(|(x, y)| x > y)
            || self
                .reasoning_output_tokens
                .zip(self.output_tokens)
                .is_some_and(|(x, y)| x > y)
            || self.total_tokens.zip(total).is_some_and(|(x, y)| x != y)
        {
            return Ok(None);
        }
        if total.is_none() || self.cache_write_input_tokens.is_some_and(|x| x != 0) {
            status.reasons.insert("incomplete_record");
        }
        Ok(Some(Metrics {
            input: self.input_tokens,
            output: self.output_tokens,
            cached_input: self.cached_input_tokens,
            cache_write: self.cache_write_input_tokens.filter(|&x| x == 0),
            reasoning: self.reasoning_output_tokens,
            reported_total: self.total_tokens,
            total,
        }))
    }
}

#[derive(Deserialize)]
struct Row<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: Option<&'a RawValue>,
    #[serde(borrow)]
    payload: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct SessionLine {
    id: String,
    #[serde(default)]
    session_id: Option<String>,
    model_provider: Option<String>,
    #[serde(default)]
    forked_from_id: Option<String>,
    #[serde(default)]
    parent_thread_id: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

#[derive(Clone, Debug)]
struct Session {
    id: String,
    session_id: Option<String>,
    model_provider: Option<String>,
    forked_from_id: Option<String>,
    parent_thread_id: Option<String>,
    timestamp: Option<DateTime<Utc>>,
    lineage: BTreeSet<String>,
}

impl Session {
    fn from_line(line: SessionLine) -> Self {
        let session_id = line.session_id.filter(|value| !value.is_empty());
        let mut lineage = BTreeSet::new();
        if let Some(id) = session_id.as_ref().filter(|id| *id != &line.id) {
            lineage.insert(id.clone());
        }
        if let Some(id) = line.forked_from_id.as_ref().filter(|id| !id.is_empty()) {
            lineage.insert(id.clone());
        }
        if let Some(id) = line.parent_thread_id.as_ref().filter(|id| !id.is_empty()) {
            lineage.insert(id.clone());
        }
        let timestamp = line.timestamp.as_deref().and_then(|value| {
            DateTime::parse_from_rfc3339(value)
                .ok()
                .map(|value| value.with_timezone(&Utc))
        });
        Self {
            id: line.id,
            session_id,
            model_provider: line.model_provider,
            forked_from_id: line.forked_from_id.filter(|id| !id.is_empty()),
            parent_thread_id: line.parent_thread_id.filter(|id| !id.is_empty()),
            timestamp,
            lineage,
        }
    }

    fn root_session_id(&self) -> &str {
        self.session_id.as_deref().unwrap_or(&self.id)
    }

    fn has_lineage(&self) -> bool {
        self.forked_from_id.is_some()
            || self.parent_thread_id.is_some()
            || self.session_id.as_deref().is_some_and(|id| id != self.id)
    }

    fn note_lineage(&mut self, other: &Session) {
        self.lineage.insert(other.id.clone());
        if let Some(id) = other.session_id.as_ref().filter(|id| !id.is_empty()) {
            self.lineage.insert(id.clone());
        }
        if let Some(id) = other.forked_from_id.as_ref().filter(|id| !id.is_empty()) {
            self.lineage.insert(id.clone());
        }
        if let Some(id) = other.parent_thread_id.as_ref().filter(|id| !id.is_empty()) {
            self.lineage.insert(id.clone());
        }
    }

    fn is_known_ancestor(&self, id: &str) -> bool {
        self.lineage.contains(id)
            || self.forked_from_id.as_deref() == Some(id)
            || self.parent_thread_id.as_deref() == Some(id)
            || self.root_session_id() == id
    }
}

#[derive(Deserialize, PartialEq, Eq)]
struct Response {
    thread_id: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    root_turn_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    usage: Counts,
    turn_token_usage: Option<Counts>,
    thread_token_usage: Option<Counts>,
}

#[derive(Deserialize)]
struct Event<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    turn_id: Option<String>,
    #[serde(borrow)]
    info: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct TokenCountInfo {
    total_token_usage: Counts,
    #[serde(default)]
    last_token_usage: Option<Counts>,
    #[serde(default)]
    last_usage_includes_reasoning: Option<bool>,
}

#[derive(Deserialize)]
struct TurnContextLine {
    #[serde(default)]
    model: Option<String>,
}

#[derive(Clone)]
struct TokenEvent {
    line: usize,
    timestamp: Option<DateTime<Utc>>,
    provider: Option<String>,
    model: Option<String>,
    total: Counts,
    last: Option<Counts>,
}

#[derive(PartialEq, Eq)]
struct Candidate {
    timestamp: DateTime<Utc>,
    provider: Option<String>,
    response: Response,
}

struct Checked {
    candidate: Candidate,
    metrics: Option<Metrics>,
    conflict: bool,
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

fn rollout_ids(path: &Path) -> Option<(&str, &str)> {
    let name = path.file_stem()?.to_str()?.strip_prefix("rollout-")?;
    let (date, rest) = name.split_at_checked(20)?;
    if !date.ends_with('-') {
        return None;
    }
    let (thread_id, rollout_id) = rest.split_once('_').unwrap_or((rest, rest));
    (valid_uuid(thread_id) && valid_uuid(rollout_id)).then_some((thread_id, rollout_id))
}

fn owned(meta: &Metadata) -> bool {
    // SAFETY: getuid takes no arguments and returns the invoking user's UID.
    meta.uid() == unsafe { libc::getuid() }
}

fn discover(
    dir: &Path,
    depth: usize,
    paths: &mut BTreeMap<String, Vec<(String, PathBuf)>>,
    status: &mut ScanStatus,
) {
    match fs::symlink_metadata(dir) {
        Ok(info) if info.is_dir() && owned(&info) && depth < 8 => {}
        Err(e) if depth == 0 && e.kind() == std::io::ErrorKind::NotFound => return,
        _ => {
            status.reasons.insert("read_error");
            return;
        }
    }
    let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NOATIME)
        .open(dir)
    else {
        status.reasons.insert("read_error");
        return;
    };
    if !file.metadata().is_ok_and(|info| owned(&info)) {
        status.reasons.insert("read_error");
        return;
    }
    // SAFETY: fdopendir takes ownership of the descriptor only on success.
    let entries = unsafe { libc::fdopendir(file.as_raw_fd()) };
    if entries.is_null() {
        status.reasons.insert("read_error");
        return;
    }
    std::mem::forget(file);
    loop {
        // SAFETY: this stream is exclusive. Copy d_name before the next readdir64.
        let name = unsafe {
            *libc::__errno_location() = 0;
            let entry = libc::readdir64(entries);
            if entry.is_null() {
                if *libc::__errno_location() != 0 {
                    status.reasons.insert("read_error");
                }
                break;
            }
            CStr::from_ptr((*entry).d_name.as_ptr()).to_bytes()
        };
        if matches!(name, b"." | b"..") {
            continue;
        }
        let path = dir.join(OsStr::from_bytes(name));
        match fs::symlink_metadata(&path) {
            Ok(ty) if ty.is_dir() => discover(&path, depth + 1, paths, status),
            Ok(ty) if path.extension().is_some_and(|ext| ext == "jsonl") => {
                if !ty.is_file() {
                    status.reasons.insert("read_error");
                } else if let Some((thread_id, rollout_id)) = rollout_ids(&path) {
                    paths
                        .entry(thread_id.to_owned())
                        .or_default()
                        .push((rollout_id.to_owned(), path));
                } else {
                    status.reasons.insert("unsupported_schema");
                }
            }
            Ok(_)
                if path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .is_some_and(|s| s.ends_with(".jsonl.gz") || s.ends_with(".jsonl.zst")) =>
            {
                status.reasons.insert("unsupported_schema");
            }
            Ok(_) => {}
            Err(_) => {
                status.reasons.insert("read_error");
            }
        }
    }
    // SAFETY: this is the only close of the successfully opened stream.
    if unsafe { libc::closedir(entries) } != 0 {
        status.reasons.insert("read_error");
    }
}

fn parse<'de, T: Deserialize<'de>>(raw: Option<&'de RawValue>) -> Option<T> {
    serde_json::from_str(raw?.get()).ok()
}

fn open_rollout(path: &Path) -> Option<(File, Metadata)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOATIME)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    (info.is_file() && owned(&info)).then_some((file, info))
}

fn fingerprint(meta: &Metadata) -> (u64, u64, i64, i64, i64, i64) {
    (
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    )
}

#[derive(Default)]
struct Rollout {
    order: Vec<String>,
    records: BTreeMap<String, Checked>,
    turns: BTreeMap<String, Counts>,
    open_turns: BTreeSet<String>,
    thread: Option<Counts>,
    usage_snapshots: Vec<Counts>,
    event_snapshots: Vec<Counts>,
    modern_event_snapshots: Vec<Counts>,
    token_events: Vec<TokenEvent>,
    first_usage_line: Option<usize>,
    saw_usage: bool,
}

fn push_snapshot(snapshots: &mut Vec<Counts>, next: Counts) {
    if snapshots.last() != Some(&next) {
        snapshots.push(next);
    }
}

impl Rollout {
    fn event(
        &mut self,
        event: Event<'_>,
        line: usize,
        timestamp: Option<DateTime<Utc>>,
        provider: Option<String>,
        model: Option<String>,
        status: &mut ScanStatus,
    ) {
        match event.kind {
            "token_count" => {
                if let Some(info) = parse::<TokenCountInfo>(event.info) {
                    if !info.total_token_usage.complete() {
                        status.reasons.insert("incomplete_record");
                    }
                    if let Some(last) = info.last_token_usage {
                        if !last.complete() {
                            status.reasons.insert("incomplete_record");
                        }
                        self.token_events.push(TokenEvent {
                            line,
                            timestamp,
                            provider,
                            model,
                            total: info.total_token_usage,
                            last: Some(last),
                        });
                    }
                    push_snapshot(&mut self.event_snapshots, info.total_token_usage);
                    let _ = info.last_usage_includes_reasoning;
                } else if event.info.is_some() {
                    status.invalid();
                } else {
                    status.reasons.insert("incomplete_record");
                }
            }
            "task_started" | "task_complete" | "turn_aborted" => {
                if let Some(id) = event.turn_id {
                    if event.kind == "task_started" {
                        if !self.open_turns.insert(id) {
                            status.reasons.insert("incomplete_record");
                        }
                    } else if !self.open_turns.remove(&id) || event.kind == "turn_aborted" {
                        status.reasons.insert("incomplete_record");
                    }
                } else {
                    status.reasons.insert("incomplete_record");
                }
            }
            "thread_rolled_back" => {
                status.reasons.insert("unsupported_schema");
            }
            _ => {}
        }
    }

    fn usage(
        &mut self,
        candidate: Candidate,
        session: &Session,
        status: &mut ScanStatus,
    ) -> Result<(), Overflow> {
        let r = &candidate.response;
        let response_id = r.response_id.as_deref().filter(|value| !value.is_empty());
        let turn = r.turn_id.as_deref().filter(|value| !value.is_empty());
        let thread_id = r.thread_id.as_deref().filter(|value| !value.is_empty());
        let session_id = r.session_id.as_deref().filter(|value| !value.is_empty());
        let root_turn = r.root_turn_id.as_deref().filter(|value| !value.is_empty());
        let (Some(key), Some(turn), Some(thread_id), Some(session_id), Some(_root_turn)) =
            (response_id, turn, thread_id, session_id, root_turn)
        else {
            status.exclude("missing_identity");
            return Ok(());
        };
        if thread_id != session.id || session_id != session.root_session_id() {
            let inherited = session.has_lineage()
                && session
                    .timestamp
                    .is_some_and(|created| candidate.timestamp < created)
                && session.is_known_ancestor(thread_id)
                && session.is_known_ancestor(session_id);
            if inherited {
                return Ok(());
            }
            status.exclude("identity_conflict");
            return Ok(());
        }
        if let Some(prior) = self.records.get_mut(key) {
            if prior.candidate == candidate {
                status.duplicates += 1;
            } else {
                prior.conflict = true;
                status.exclude("identity_conflict");
            }
            return Ok(());
        }
        let previous_thread = self.thread.take().unwrap_or(if self.order.is_empty() {
            self.event_snapshots.last().copied().unwrap_or(Counts::ZERO)
        } else {
            Counts::default()
        });
        let previous_turn = self.turns.remove(turn).unwrap_or(Counts::ZERO);
        let metrics = r.usage.normalize(status)?;
        let mut cumulative_mismatch = false;
        for (next, previous) in [
            (r.thread_token_usage, previous_thread),
            (r.turn_token_usage, previous_turn),
        ] {
            if !next.is_some_and(Counts::complete) {
                status.reasons.insert("incomplete_record");
            }
            if next.is_some_and(|n| !n.accepts(previous, r.usage)) {
                cumulative_mismatch = true;
            }
        }
        if cumulative_mismatch {
            status.reasons.insert("counter_mismatch");
        }
        self.thread = r.thread_token_usage;
        self.turns
            .insert(turn.to_owned(), r.turn_token_usage.unwrap_or_default());
        if let Some(next) = self.thread {
            push_snapshot(&mut self.usage_snapshots, next);
        }
        if metrics.is_none() {
            status.reasons.insert("counter_mismatch");
        }
        self.order.push(key.to_owned());
        self.records.insert(
            key.to_owned(),
            Checked {
                candidate,
                metrics,
                conflict: false,
            },
        );
        Ok(())
    }

    fn recover_legacy(
        &mut self,
        session: &Session,
        status: &mut ScanStatus,
    ) -> Result<(), Overflow> {
        if self.token_events.is_empty() {
            return Ok(());
        }
        let mut modern_records = Vec::new();
        let mut modern_exact: BTreeMap<(Counts, Counts), Vec<usize>> = BTreeMap::new();
        if self.saw_usage {
            for record in self.records.values() {
                let response = &record.candidate.response;
                if let Some(total) = response.thread_token_usage {
                    let index = modern_records.len();
                    modern_records.push((response.usage, total));
                    modern_exact
                        .entry((response.usage, total))
                        .or_default()
                        .push(index);
                }
            }
        }
        let modern_incomplete = modern_records
            .iter()
            .any(|(usage, total)| !usage.complete() || !total.complete());
        let mut modern_used = vec![false; modern_records.len()];
        let mut previous_pair: Option<(Counts, Counts)> = None;
        let mut previous_total: Option<Counts> = None;
        let mut legacy_keys = Vec::new();
        for event in std::mem::take(&mut self.token_events) {
            let Some(last) = event.last else {
                continue;
            };
            let pair = (last, event.total);
            if previous_pair == Some(pair) {
                continue;
            }
            previous_pair = Some(pair);
            let matches_modern = if self.saw_usage {
                let mut matched = false;
                if let Some(indices) = modern_exact.get(&pair)
                    && let Some(index) = indices.iter().copied().find(|index| !modern_used[*index])
                {
                    modern_used[index] = true;
                    matched = true;
                }
                if !matched && (modern_incomplete || !last.complete() || !event.total.complete()) {
                    for (index, (usage, total)) in modern_records.iter().enumerate() {
                        if !modern_used[index]
                            && usage.agrees_with(last)
                            && total.agrees_with(event.total)
                        {
                            modern_used[index] = true;
                            matched = true;
                            break;
                        }
                    }
                }
                matched
            } else {
                false
            };
            if matches_modern {
                push_snapshot(&mut self.modern_event_snapshots, event.total);
                previous_total = Some(event.total);
                continue;
            }
            let eligible = !self.saw_usage
                || self
                    .first_usage_line
                    .is_some_and(|first| event.line < first);
            if !eligible {
                if self.saw_usage {
                    status.reasons.insert("counter_mismatch");
                }
                previous_total = Some(event.total);
                continue;
            }
            if session.has_lineage()
                && session.timestamp.is_some_and(|created| {
                    event.timestamp.is_some_and(|timestamp| timestamp < created)
                })
            {
                previous_pair = None;
                continue;
            }
            if !event.total.has_inclusive_counts() || !last.has_inclusive_counts() {
                status.reasons.insert("incomplete_record");
                previous_total = Some(event.total);
                continue;
            }
            let Some(timestamp) = event.timestamp else {
                status.exclude("missing_time");
                previous_total = Some(event.total);
                continue;
            };
            let accepted_transition = match previous_total {
                None => event.total.at_least_known(last),
                Some(previous) => {
                    let expected = previous.checked_add(last)?;
                    expected == event.total || (event.total != previous && event.total == last)
                }
            };
            previous_total = Some(event.total);
            if !accepted_transition {
                status.reasons.insert("counter_mismatch");
                continue;
            }
            let Some(metrics) = last.normalize(status)? else {
                status.reasons.insert("counter_mismatch");
                continue;
            };
            let key = format!(
                "\0legacy:{}:{}:{}:{}:{:?}:{:?}",
                session.id,
                session.root_session_id(),
                timestamp.timestamp(),
                timestamp.timestamp_subsec_nanos(),
                event.total.values(),
                last.values(),
            );
            let response = Response {
                thread_id: Some(session.id.clone()),
                session_id: Some(session.root_session_id().to_owned()),
                turn_id: None,
                root_turn_id: None,
                response_id: Some(key.clone()),
                model: event.model.clone(),
                usage: last,
                turn_token_usage: None,
                thread_token_usage: Some(event.total),
            };
            let candidate = Candidate {
                timestamp,
                provider: event.provider.clone(),
                response,
            };
            if let Some(prior) = self.records.get_mut(&key) {
                if prior.candidate == candidate {
                    status.duplicates += 1;
                } else {
                    prior.conflict = true;
                    status.exclude("identity_conflict");
                }
                continue;
            }
            self.records.insert(
                key.clone(),
                Checked {
                    candidate,
                    metrics: Some(metrics),
                    conflict: false,
                },
            );
            legacy_keys.push(key);
        }
        if !legacy_keys.is_empty() {
            if self.saw_usage {
                legacy_keys.extend(std::mem::take(&mut self.order));
                self.order = legacy_keys;
            } else {
                self.order.extend(legacy_keys);
            }
        }
        Ok(())
    }
}

fn read_rollout(path: &Path, id: &str, status: &mut ScanStatus) -> Result<Rollout, Overflow> {
    let mut rollout = Rollout::default();
    let Some((file, initial)) = open_rollout(path) else {
        status.reasons.insert("read_error");
        return Ok(rollout);
    };
    let mut reader = BufReader::new((&file).take(initial.len()));
    let mut bytes = Vec::new();
    let mut metadata: Option<Session> = None;
    let mut current_model: Option<String> = None;
    for line in 0..=MAX_RECORDS {
        if line == MAX_RECORDS {
            match reader.fill_buf() {
                Ok([]) => {}
                Ok(_) => {
                    status.reasons.insert("incomplete_record");
                }
                Err(_) => {
                    status.reasons.insert("read_error");
                }
            }
            break;
        }
        bytes.clear();
        match (&mut reader)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) => break,
            Ok(n) if n as u64 > MAX_LINE => {
                status.invalid();
                if !bytes.ends_with(b"\n") && reader.skip_until(b'\n').is_err() {
                    status.reasons.insert("read_error");
                    break;
                }
                continue;
            }
            Ok(_) if !bytes.ends_with(b"\n") => {
                status.reasons.insert("incomplete_record");
                break;
            }
            Err(_) => {
                status.reasons.insert("read_error");
                break;
            }
            _ => {}
        }
        let Ok(row) = serde_json::from_slice::<Row>(&bytes) else {
            status.invalid();
            continue;
        };
        match row.kind {
            "session_meta" => {
                let Some(raw) = parse::<SessionLine>(row.payload) else {
                    status.invalid();
                    break;
                };
                let mut session = Session::from_line(raw);
                if session.timestamp.is_none() {
                    session.timestamp = parse::<DateTime<Utc>>(row.timestamp);
                }
                if let Some(current) = metadata.as_mut() {
                    if session.id == current.id {
                        if let Some(session_id) = session.session_id.as_deref()
                            && session_id != current.root_session_id()
                        {
                            status.reasons.insert("identity_conflict");
                            break;
                        }
                        if session.model_provider.is_some() {
                            current.model_provider = session.model_provider.clone();
                        }
                        if current.forked_from_id.is_none() {
                            current.forked_from_id = session.forked_from_id.clone();
                        }
                        if current.parent_thread_id.is_none() {
                            current.parent_thread_id = session.parent_thread_id.clone();
                        }
                        current.note_lineage(&session);
                    } else if session.id == id {
                        status.reasons.insert("identity_conflict");
                        break;
                    } else if current.is_known_ancestor(&session.id) {
                        // Forked rollouts can embed copied ancestor session metadata.
                        current.note_lineage(&session);
                    } else {
                        status.reasons.insert("identity_conflict");
                        break;
                    }
                } else {
                    if session.id != id {
                        status.reasons.insert("identity_conflict");
                        break;
                    }
                    metadata = Some(session);
                }
            }
            "turn_context" => {
                if let Some(context) = parse::<TurnContextLine>(row.payload)
                    && let Some(model) = context.model.filter(|model| !model.is_empty())
                {
                    current_model = Some(model);
                }
            }
            "event_msg" => {
                if let Some(event) = parse::<Event>(row.payload) {
                    let timestamp = parse::<DateTime<Utc>>(row.timestamp);
                    if metadata.as_ref().is_some_and(|session| {
                        session.has_lineage()
                            && session.timestamp.is_some_and(|created| {
                                timestamp.is_some_and(|timestamp| timestamp < created)
                            })
                    }) {
                        continue;
                    }
                    let timestamp = if event.kind == "token_count" {
                        timestamp
                    } else {
                        None
                    };
                    let provider = metadata
                        .as_ref()
                        .and_then(|session| session.model_provider.clone());
                    rollout.event(
                        event,
                        line,
                        timestamp,
                        provider,
                        current_model.clone(),
                        status,
                    );
                } else {
                    status.invalid();
                }
            }
            "token_usage_record" => {
                rollout.saw_usage = true;
                let Some(session) = metadata.as_ref() else {
                    status.exclude("missing_identity");
                    continue;
                };
                let Some(response) = parse::<Response>(row.payload) else {
                    status.invalid();
                    continue;
                };
                if response.thread_id.as_deref() == Some(session.id.as_str())
                    && response.session_id.as_deref() == Some(session.root_session_id())
                    && rollout.first_usage_line.is_none()
                {
                    rollout.first_usage_line = Some(line);
                }
                let Some(timestamp) = parse::<DateTime<Utc>>(row.timestamp) else {
                    status.exclude("missing_time");
                    continue;
                };
                rollout.usage(
                    Candidate {
                        timestamp,
                        provider: session.model_provider.clone(),
                        response,
                    },
                    session,
                    status,
                )?;
            }
            _ => {}
        }
    }
    if !file
        .metadata()
        .is_ok_and(|after| fingerprint(&after) == fingerprint(&initial))
    {
        status.reasons.insert("incomplete_record");
    }
    if let Some(session) = metadata.as_ref() {
        rollout.recover_legacy(session, status)?;
    }
    if metadata.is_none() {
        status.reasons.insert("unsupported_schema");
    }
    if !rollout.open_turns.is_empty() {
        status.reasons.insert("incomplete_record");
    }
    if rollout.saw_usage
        && (rollout.usage_snapshots.len() != rollout.modern_event_snapshots.len()
            || rollout
                .usage_snapshots
                .iter()
                .zip(&rollout.modern_event_snapshots)
                .any(|(&usage, &event)| !usage.agrees_with(event)))
    {
        status.reasons.insert("counter_mismatch");
    }
    Ok(rollout)
}

fn is_subsequence(short: &[String], long: &[String]) -> bool {
    let mut rest = short.iter().peekable();
    for key in long {
        if rest.peek() == Some(&key) {
            rest.next();
        }
    }
    rest.next().is_none()
}

fn scan_session(
    id: &str,
    mut paths: Vec<(String, PathBuf)>,
    status: &mut ScanStatus,
    emit: &mut impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<bool, Overflow> {
    paths.sort_unstable();
    let mut groups: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for (rollout_id, path) in paths {
        groups.entry(rollout_id).or_default().push(path);
    }
    let mut ambiguous = BTreeSet::new();
    let mut records: BTreeMap<String, Checked> = BTreeMap::new();
    for group in groups.values() {
        let mut reference = Vec::new();
        for path in group {
            let rollout = read_rollout(path, id, status)?;
            let extends = is_subsequence(&reference, &rollout.order);
            if !extends && !is_subsequence(&rollout.order, &reference) {
                // Neither ordering explains the other, so only their common prefix is reliable.
                let prefix = reference
                    .iter()
                    .zip(&rollout.order)
                    .take_while(|(a, b)| a == b)
                    .count();
                ambiguous.extend(
                    reference[prefix..]
                        .iter()
                        .chain(&rollout.order[prefix..])
                        .cloned(),
                );
                status.reasons.insert("identity_conflict");
            }
            if extends {
                reference = rollout.order;
            }
            for (key, entry) in rollout.records {
                if let Some(old) = records.get_mut(&key) {
                    if old.candidate == entry.candidate {
                        status.duplicates += 1;
                        old.metrics = old.metrics.or(entry.metrics);
                        old.conflict |= entry.conflict;
                    } else {
                        old.conflict = true;
                        status.exclude("identity_conflict");
                    }
                } else {
                    records.insert(key, entry);
                }
            }
        }
    }
    let mut accepted = false;
    for (key, record) in records {
        let conflict = record.conflict || ambiguous.contains(&key);
        let Some(metrics) = record.metrics.filter(|_| !conflict) else {
            status.exclude(if conflict {
                "identity_conflict"
            } else {
                "counter_mismatch"
            });
            continue;
        };
        emit(UsageRecord::Increment(Increment {
            agent: Agent::Codex,
            session_key: id.to_owned(),
            event_key: key,
            occurred_at: record.candidate.timestamp,
            day: None,
            provider: label(&record.candidate.provider, status),
            model: label(&record.candidate.response.model, status),
            metrics,
        }))?;
        accepted = true;
    }
    Ok(accepted)
}

pub fn scan(
    root: &Path,
    mut emit: impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<ScanStatus, Overflow> {
    let mut status = ScanStatus::new(Agent::Codex);
    let mut files = BTreeMap::new();
    match fs::symlink_metadata(root) {
        Ok(info) if info.is_dir() && owned(&info) => {
            for name in ["sessions", "archived_sessions"] {
                discover(&root.join(name), 0, &mut files, &mut status);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        _ => {
            status.reasons.insert("read_error");
        }
    }
    let mut accepted = false;
    for (id, paths) in files {
        accepted |= scan_session(&id, paths, &mut status, &mut emit)?;
    }
    Ok(status.finish(accepted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn breakdowns_are_subsets_and_unavailable_breakdown_stays_null() {
        let mut status = ScanStatus::new(Agent::Codex);
        let usage = Counts {
            input_tokens: Some(50),
            output_tokens: Some(10),
            cached_input_tokens: Some(30),
            reasoning_output_tokens: Some(7),
            total_tokens: Some(60),
            ..Counts::default()
        };
        let metrics = usage.normalize(&mut status).unwrap().unwrap();
        assert_eq!(metrics.total, Some(60));
        assert_eq!(metrics.cache_write, None);
        assert!(status.reasons.is_empty());
        assert!(
            Counts {
                reasoning_output_tokens: Some(11),
                ..usage
            }
            .normalize(&mut status)
            .unwrap()
            .is_none()
        );
        assert!(
            Counts {
                cached_input_tokens: Some(51),
                ..usage
            }
            .normalize(&mut status)
            .unwrap()
            .is_none()
        );
        assert!(
            Counts {
                total_tokens: Some(61),
                ..usage
            }
            .normalize(&mut status)
            .unwrap()
            .is_none()
        );
        assert!(
            Counts {
                input_tokens: Some(u64::MAX),
                ..usage
            }
            .normalize(&mut status)
            .is_err()
        );
    }

    #[test]
    fn cumulative_checks_reject_resets_and_gaps() {
        let before = Counts {
            input_tokens: Some(100),
            ..Counts::ZERO
        };
        let delta = Counts {
            input_tokens: Some(20),
            ..Counts::ZERO
        };
        assert!(
            Counts {
                input_tokens: Some(120),
                ..Counts::ZERO
            }
            .accepts(before, delta)
        );
        assert!(
            !Counts {
                input_tokens: Some(121),
                ..Counts::ZERO
            }
            .accepts(before, delta)
        );
        assert!(
            !Counts {
                input_tokens: Some(20),
                ..Counts::ZERO
            }
            .accepts(before, delta)
        );
    }
}
