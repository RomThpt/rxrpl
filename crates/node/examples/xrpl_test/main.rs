//! Offline execution of XRPL Commons transaction fixtures.
mod scopes;
mod setup;
mod transaction;

use rxrpl_tx_engine::{TransactorRegistry, TxEngine, handlers};
use scopes::{Scope, Scopes};
use serde::Deserialize;
use serde_json::{Value, json, value::RawValue};
use setup::Env;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub fn registry() -> TransactorRegistry {
    let mut registry = TransactorRegistry::new();
    handlers::register_phase_a(&mut registry);
    handlers::register_phase_b(&mut registry);
    handlers::register_phase_c1(&mut registry);
    handlers::register_phase_c2(&mut registry);
    handlers::register_phase_c3(&mut registry);
    handlers::register_phase_d1(&mut registry);
    handlers::register_phase_d2(&mut registry);
    handlers::register_phase_e(&mut registry);
    handlers::register_phase_f(&mut registry);
    handlers::register_batch(&mut registry);
    handlers::register_hooks(&mut registry);
    handlers::register_stubs(&mut registry);
    handlers::register_pseudo(&mut registry);
    registry
}

#[derive(Deserialize)]
struct Fixture<'a> {
    env: Option<Value>,
    depends_on: Option<String>,
    // The largest files are hundreds of MB. Materialize just one step at a time.
    #[serde(borrow)]
    steps: Vec<&'a RawValue>,
}

// A setup-only file may still supply state to a dependent scenario. Skip
// standalone accounting only for a known sequence of setup operations.
fn setup_only(steps: &[&RawValue]) -> bool {
    #[derive(Deserialize)]
    struct Step<'a> {
        op: &'a str,
    }
    steps.iter().all(|raw| {
        matches!(
            serde_json::from_str::<Step<'_>>(raw.get()),
            Ok(Step {
                op: "env_reset" | "fund" | "close" | "enable_amendment" | "trust" | "modify_state"
            })
        )
    })
}

#[derive(Debug)]
enum Failure {
    Invalid(String),
    Unsupported(String),
    Diverged(String),
    Blocked(String),
    NoTransactions,
}

impl Failure {
    fn detail(self) -> (&'static str, String) {
        match self {
            Self::Invalid(s) => ("invalid", s),
            Self::Unsupported(s) => ("unsupported", s),
            Self::Diverged(s) => ("diverged", s),
            Self::Blocked(s) => ("blocked", s),
            Self::NoTransactions => ("no_transactions", "no transaction assertions".into()),
        }
    }
}

#[derive(Default)]
struct Progress {
    step: usize,
    checked: usize,
    restored: usize,
    live_presets: usize,
}

fn sibling(file: &Path, name: &str) -> Result<PathBuf, Failure> {
    if name.is_empty() || name.contains(['/', '\\']) || matches!(name, "." | "..") {
        return Err(Failure::Invalid("invalid dependency name".into()));
    }
    Ok(file.with_file_name(format!("{name}.json")))
}

fn replay(
    file: &Path,
    engine: &TxEngine,
    progress: &mut Progress,
    ancestors: &mut HashSet<PathBuf>,
    scopes: &Scopes,
) -> Result<Env, Failure> {
    if !ancestors.insert(file.to_owned()) {
        return Err(Failure::Invalid("cyclic depends_on".into()));
    }
    let bytes = fs::read(file).map_err(|e| Failure::Invalid(e.to_string()))?;
    if bytes.starts_with(b"version https://git-lfs.github.com/spec/") {
        return Err(Failure::Invalid("unresolved Git LFS pointer".into()));
    }
    let fixture: Fixture =
        serde_json::from_slice(&bytes).map_err(|e| Failure::Invalid(e.to_string()))?;
    let unchanged = Scope::default();
    let scope = if let Some(plan) = scopes.lookup(file, &bytes)? {
        progress.restored += usize::from(plan.changes_replay());
        plan
    } else {
        &unchanged
    };
    if ancestors.len() == 1 && setup_only(&fixture.steps) {
        return Err(Failure::NoTransactions);
    }
    let mut env = if let Some(name) = fixture.depends_on.as_ref().or(scope.after.as_ref()) {
        let path = sibling(file, name)?;
        let mut earlier = Progress::default();
        let result = replay(&path, engine, &mut earlier, ancestors, scopes);
        progress.restored += earlier.restored;
        progress.live_presets += earlier.live_presets;
        Some(result.map_err(|err| {
            let (kind, message) = err.detail();
            Failure::Blocked(format!("{name} step {} ({kind}) {message}", earlier.step))
        })?)
    } else {
        scopes.initial(file, scope, fixture.env.as_ref())?
    };
    for (index, raw) in fixture.steps.iter().enumerate() {
        progress.step = index + 1;
        if scope.reset_before == Some(progress.step) {
            env = Some(scopes::fresh(fixture.env.as_ref())?);
        }
        let step: Value =
            serde_json::from_str(raw.get()).map_err(|e| Failure::Invalid(e.to_string()))?;
        let op = step["op"]
            .as_str()
            .ok_or_else(|| Failure::Invalid("missing op".into()))?;
        if op == "env_reset" {
            env = Some(Env::new(&step["env"]).map_err(Failure::Invalid)?);
            continue;
        }
        let env = env
            .as_mut()
            .ok_or_else(|| Failure::Invalid("no initial env or dependency".into()))?;
        match op {
            "tx" | "retry" => {
                transaction::check(engine, env, &step)?;
                progress.checked += 1;
            }
            "enable_amendment" if scopes.live_presets => {
                env.setup(&step).map_err(Failure::Unsupported)?;
                env.activate_pending();
                progress.live_presets += 1;
            }
            "fund" | "close" | "enable_amendment" | "trust" | "modify_state" => {
                env.setup(&step).map_err(Failure::Unsupported)?;
            }
            _ => return Err(Failure::Unsupported(format!("unknown op {op}"))),
        }
    }
    env.ok_or_else(|| Failure::Invalid("no environment".into()))
}

fn report(path: &Path, engine: &TxEngine, scopes: &Scopes) -> Value {
    let mut progress = Progress::default();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        replay(path, engine, &mut progress, &mut HashSet::new(), scopes)
    }));
    let (status, message) = match result {
        Err(_) => ("panic", "panic during fixture execution".into()),
        Ok(Err(err)) => err.detail(),
        Ok(Ok(_)) if progress.checked == 0 => Failure::NoTransactions.detail(),
        Ok(Ok(_)) => ("passed", String::new()),
    };
    let mut row = json!({"file":path,"status":status,"step":progress.step,"checked":progress.checked,"detail":message});
    if progress.restored != 0 {
        row["restored_scopes"] = json!(progress.restored);
    }
    if progress.live_presets != 0 {
        row["live_presets"] = json!(progress.live_presets);
    }
    row
}

fn collect(root: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            collect(&path, files)?;
        } else if kind.is_file() && path.extension().is_some_and(|s| s == "json") {
            files.push(path);
        }
    }
    Ok(())
}

const CORPUS_SIZE: usize = 1518;

fn summary(counts: &BTreeMap<String, usize>, full: bool) -> Value {
    let files: usize = counts.values().sum();
    let executable = files - counts.get("no_transactions").copied().unwrap_or(0);
    let ok = (!full || files == CORPUS_SIZE)
        && executable > 0
        && counts.get("passed") == Some(&executable);
    json!({"files":files,"expected_files":full.then_some(CORPUS_SIZE),
           "executable":executable,"counts":counts,"ok":ok})
}

fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args_os().skip(1).peekable();
    let full = args.next_if(|s| s == "--full").is_some();
    let restore = args.next_if(|s| s == "--restore-scopes").is_some();
    let mut scopes = if restore {
        Scopes::recorded()
    } else {
        Scopes::default()
    };
    scopes.live_presets = args.next_if(|s| s == "--jtx-presets").is_some();
    let usage = "usage: xrpl_test [--full] [--restore-scopes] [--jtx-presets] PATH";
    let root = PathBuf::from(args.next().ok_or(usage)?);
    if args.next().is_some() || (full && !root.is_dir()) {
        return Err(usage.into());
    }
    let mut files = vec![];
    if root.is_file() {
        files.push(root.clone());
    } else {
        collect(&root, &mut files).map_err(|e| e.to_string())?;
        files.sort();
    }
    if files.is_empty() {
        return Err("no JSON fixtures found".into());
    }
    let engine = TxEngine::new(registry());
    let mut counts = BTreeMap::<String, usize>::new();
    let mut checked = 0;
    let mut affected = 0;
    let mut using_presets = 0;
    for file in &files {
        let mut row = report(file, &engine, &scopes);
        using_presets += usize::from(row.get("live_presets").is_some());
        if row.get("restored_scopes").is_some() {
            affected += 1;
        }
        if root != *file {
            row["file"] = json!(file.strip_prefix(&root).unwrap());
        }
        *counts
            .entry(row["status"].as_str().unwrap().into())
            .or_default() += 1;
        checked += row["checked"].as_u64().unwrap();
        println!("{row}");
    }
    let mut result = summary(&counts, full);
    if restore {
        result["files_using_restored_scopes"] = json!(affected);
    }
    if scopes.live_presets {
        result["files_using_live_presets"] = json!(using_presets);
    }
    result["checked"] = json!(checked);
    println!("{result}");
    Ok(if result["ok"] == true {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn main() -> ExitCode {
    run().unwrap_or_else(|message| {
        eprintln!("{message}");
        ExitCode::from(2)
    })
}

#[cfg(test)]
mod tests;
