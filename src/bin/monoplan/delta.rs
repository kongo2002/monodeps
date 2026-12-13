use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::DeltaLimits;
use crate::git;

pub const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub base: String,
    pub head: String,
    // stored because the previous head is usually unreachable after a rebase
    pub patch_id: String,
    pub chain: u32,
    pub full_build_at: u64,
}

impl State {
    // `None` if there is no file, which is the regular cache-miss case
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let content = match std::fs::read_to_string(path) {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(err).with_context(|| format!("cannot read state {}", path.display()));
            }
        };

        serde_json::from_str(&content)
            .map(Some)
            .with_context(|| format!("invalid state file {}", path.display()))
    }

    pub fn write(&self, path: &Path) -> Result<()> {
        std::fs::write(path, serde_json::to_string(self)?)
            .with_context(|| format!("cannot write state {}", path.display()))
    }
}

#[derive(Default)]
pub struct Delta {
    pub previous: Option<State>,
    pub force_full: bool,
    pub now: u64,
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Full(String),
    Delta(State),
}

// Delta is only safe if the previous green run validated exactly the same changes on an
// ancestor of the current base; anything else falls back to a full build.
pub fn decide(
    dir: &Path,
    delta: &Delta,
    limits: &DeltaLimits,
    base: &str,
    patch_id: &str,
) -> Result<Decision> {
    if delta.force_full {
        return Ok(Decision::Full("full build forced".to_owned()));
    }

    let Some(previous) = &delta.previous else {
        return Ok(Decision::Full("no previous state".to_owned()));
    };

    if previous.version != STATE_VERSION {
        return Ok(Decision::Full(format!(
            "unsupported state version {}",
            previous.version
        )));
    }

    if previous.chain >= limits.max_chain {
        return Ok(Decision::Full(format!(
            "delta chain limit of {} reached",
            limits.max_chain
        )));
    }

    if delta.now.saturating_sub(previous.full_build_at) > limits.max_age.as_secs() {
        return Ok(Decision::Full(
            "last full build exceeds the maximum age".to_owned(),
        ));
    }

    if git::rev_parse(dir, &previous.base).is_err() {
        if git::is_shallow(dir)? {
            bail!(
                "previous base {} from state not found in shallow clone (incomplete fetch?)",
                previous.base
            );
        }
        // a complete clone contains every ancestor of `base`, so the previous base was rewritten
        return Ok(Decision::Full(format!(
            "previous base {} no longer exists",
            previous.base
        )));
    }

    if !git::is_ancestor(dir, &previous.base, base)? {
        return Ok(Decision::Full(format!(
            "previous base {} is not an ancestor of {base}",
            previous.base
        )));
    }

    if previous.patch_id != patch_id {
        return Ok(Decision::Full(
            "changes differ from the previous run".to_owned(),
        ));
    }

    Ok(Decision::Delta(previous.clone()))
}
