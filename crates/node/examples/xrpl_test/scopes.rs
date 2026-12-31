//! Environment boundaries lost when the recorder switched test case names.
//! Only applies to the pinned xrpl-test revision 2acf16e6. See AGENTS.md.
use super::{Env, Failure, Fixture};
use rxrpl_tx_engine::FeeSettings;
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeVote {
    base_fee: u64,
    reserve_base: u64,
    reserve_increment: u64,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    sha256: String,
    pub after: Option<String>,
    pub reset_before: Option<usize>,
    env_from: Option<String>,
    setup_from: Option<String>,
    initial_without: Option<String>,
    fee_vote: Option<FeeVote>,
}

impl Scope {
    pub fn changes_replay(&self) -> bool {
        self.after.is_some()
            || self.reset_before.is_some()
            || self.env_from.is_some()
            || self.setup_from.is_some()
            || self.initial_without.is_some()
            || self.fee_vote.is_some()
    }
}

#[derive(Default, Deserialize)]
#[serde(transparent)]
pub(super) struct Scopes {
    entries: BTreeMap<String, Scope>,
    #[serde(skip)]
    pub live_presets: bool,
}

impl Scopes {
    pub fn recorded() -> Self {
        serde_json::from_str(include_str!("scopes.json")).expect("valid scope map")
    }

    pub fn lookup(&self, path: &Path, bytes: &[u8]) -> Result<Option<&Scope>, Failure> {
        if self.entries.is_empty() {
            return Ok(None);
        }
        let Some(suite) = path.parent().and_then(Path::file_name) else {
            return Ok(None);
        };
        let Some(name) = path.file_name() else {
            return Ok(None);
        };
        let key = format!("{}/{}", suite.to_string_lossy(), name.to_string_lossy());
        let Some(scope) = self.entries.get(&key) else {
            return Ok(None);
        };
        if scope.sha256 != hex::encode(rxrpl_crypto::sha256(bytes)) {
            return Err(Failure::Invalid(format!("scope input changed: {key}")));
        }
        Ok(Some(scope))
    }

    // Some Env constructors were recorded in the previous file. A new
    // independent scope can supply its configuration or its own setup
    // operations. Transaction dependencies always run through replay().
    pub fn initial(
        &self,
        file: &Path,
        scope: &Scope,
        recorded: Option<&Value>,
    ) -> Result<Option<Env>, Failure> {
        if let Some(name) = scope.env_from.as_ref().or(scope.setup_from.as_ref()) {
            let donor = super::sibling(file, name)?;
            let bytes = fs::read(&donor).map_err(|e| Failure::Invalid(format!("{name}: {e}")))?;
            let plan = self
                .lookup(&donor, &bytes)?
                .ok_or_else(|| Failure::Invalid(format!("unpinned source: {name}")))?;
            let source: Fixture =
                serde_json::from_slice(&bytes).map_err(|e| Failure::Invalid(e.to_string()))?;
            let mut env = fresh(source.env.as_ref())?;
            if scope.setup_from.is_some() {
                let first = plan
                    .reset_before
                    .filter(|&n| n > 1 && n <= source.steps.len())
                    .ok_or_else(|| Failure::Invalid(format!("missing fresh scope: {name}")))?;
                for raw in &source.steps[first - 1..] {
                    let step: Value = serde_json::from_str(raw.get())
                        .map_err(|e| Failure::Invalid(e.to_string()))?;
                    if !matches!(step["op"].as_str(), Some("fund" | "close")) {
                        return Err(Failure::Invalid(format!("non-setup operation in {name}")));
                    }
                    env.setup(&step).map_err(Failure::Unsupported)?;
                }
            }
            return Ok(Some(env));
        }
        if let Some(feature) = &scope.initial_without {
            let mut config = recorded
                .cloned()
                .ok_or_else(|| Failure::Invalid("missing scope configuration".into()))?;
            let features = config["amendments_enabled"]
                .as_array_mut()
                .ok_or_else(|| Failure::Invalid("invalid amendments_enabled".into()))?;
            let index = features
                .iter()
                .position(|v| v == feature)
                .ok_or_else(|| Failure::Invalid(format!("missing amendment: {feature}")))?;
            features.remove(index);
            return fresh(Some(&config)).map(Some);
        }
        let mut env = recorded
            .map(Env::new)
            .transpose()
            .map_err(Failure::Invalid)?;
        // The five TxQ overrides in TxQ_test.cpp belong to the initial
        // environment only. A recorded env_reset creates an independent Env.
        if let Some(vote) = &scope.fee_vote {
            env.as_mut()
                .ok_or_else(|| Failure::Invalid("fee vote without initial env".into()))?
                .fee_vote = FeeSettings {
                base_fee: vote.base_fee,
                reserve_base: vote.reserve_base,
                reserve_increment: vote.reserve_increment,
            };
        }
        Ok(env)
    }
}

pub(super) fn fresh(recorded: Option<&Value>) -> Result<Env, Failure> {
    let config = recorded.ok_or_else(|| Failure::Invalid("missing scope configuration".into()))?;
    Env::new(config).map_err(Failure::Invalid)
}
