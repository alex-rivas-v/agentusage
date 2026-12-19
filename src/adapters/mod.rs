mod codex;
mod opencode;

use std::path::Path;

use crate::usage::{Agent, Overflow, ScanStatus, UsageRecord};

const MAX_RECORDS: usize = 100_000;

pub fn scan(
    agent: Agent,
    root: Option<&Path>,
    emit: impl FnMut(UsageRecord) -> Result<(), Overflow>,
) -> Result<ScanStatus, Overflow> {
    let reason = match (agent, root) {
        (Agent::Codex, Some(root)) => return codex::scan(root, emit),
        (Agent::Codex, None) => "read_error",
        (Agent::OpenCode, _) => return opencode::scan(emit),
        (Agent::ClaudeCode, _) => "unsupported_source",
    };
    let mut status = ScanStatus::new(agent);
    status.reasons.insert(reason);
    Ok(status)
}

fn label(value: &Option<String>, status: &mut ScanStatus) -> Option<String> {
    let value = value.as_ref()?;
    if value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
    {
        Some(value.clone())
    } else {
        status.reasons.insert("invalid_label");
        None
    }
}
