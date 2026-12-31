//! Offline execution of XRPL Commons transaction fixtures.
mod setup;
mod transaction;

use rxrpl_tx_engine::{TransactorRegistry, TxEngine, handlers};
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
    // Materialize only the current step or a contiguous post-close retry group.
    #[serde(borrow)]
    steps: Vec<&'a RawValue>,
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
}

fn is_retry(raw: &RawValue) -> bool {
    #[derive(Deserialize)]
    struct Operation<'a> {
        op: &'a str,
    }
    serde_json::from_str::<Operation<'_>>(raw.get()).is_ok_and(|step| step.op == "retry")
}

fn replay(
    file: &Path,
    engine: &TxEngine,
    progress: &mut Progress,
    ancestors: &mut HashSet<PathBuf>,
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
    if fixture.steps.is_empty() {
        return Err(Failure::NoTransactions);
    }
    let mut env = if let Some(name) = fixture.depends_on {
        if name.is_empty() || name.contains(['/', '\\']) || matches!(name.as_str(), "." | "..") {
            return Err(Failure::Invalid("invalid dependency name".into()));
        }
        let path = file.with_file_name(format!("{name}.json"));
        let mut earlier = Progress::default();
        Some(
            replay(&path, engine, &mut earlier, ancestors).map_err(|err| {
                let (kind, message) = err.detail();
                Failure::Blocked(format!("{name} step {} ({kind}) {message}", earlier.step))
            })?,
        )
    } else {
        fixture
            .env
            .as_ref()
            .map(Env::new)
            .transpose()
            .map_err(Failure::Invalid)?
    };
    let mut steps = fixture.steps.iter().enumerate().peekable();
    while let Some((index, raw)) = steps.next() {
        progress.step = index + 1;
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
            "fund" | "close" | "enable_amendment" | "trust" | "modify_state" => {
                env.setup(&step).map_err(Failure::Unsupported)?;
                if op == "close" {
                    let mut retries = Vec::new();
                    while let Some((position, raw)) = steps.next_if(|(_, raw)| is_retry(raw)) {
                        retries.push(serde_json::from_str(raw.get()).map_err(|e| {
                            progress.step = position + 1;
                            Failure::Invalid(e.to_string())
                        })?);
                    }
                    if !retries.is_empty() {
                        transaction::check_retries(engine, env, &retries, progress)?;
                    }
                }
            }
            _ => return Err(Failure::Unsupported(format!("unknown op {op}"))),
        }
    }
    env.ok_or_else(|| Failure::Invalid("no environment".into()))
}

fn report(path: &Path, engine: &TxEngine) -> Value {
    let mut progress = Progress::default();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        replay(path, engine, &mut progress, &mut HashSet::new())
    }));
    let (status, message) = match result {
        Err(_) => ("panic", "panic during fixture execution".into()),
        Ok(Err(err)) => err.detail(),
        Ok(Ok(_)) if progress.checked == 0 => Failure::NoTransactions.detail(),
        Ok(Ok(_)) => ("passed", String::new()),
    };
    json!({"file":path,"status":status,"step":progress.step,"checked":progress.checked,"detail":message})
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
fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args_os().skip(1).peekable();
    let full = args.next_if(|s| s == "--full").is_some();
    let usage = "usage: xrpl_test [--full] PATH";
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
    for file in &files {
        let mut row = report(file, &engine);
        if root != *file {
            row["file"] = json!(file.strip_prefix(&root).unwrap());
        }
        *counts
            .entry(row["status"].as_str().unwrap().into())
            .or_default() += 1;
        checked += row["checked"].as_u64().unwrap();
        println!("{row}");
    }
    let ok = (!full || files.len() == CORPUS_SIZE) && counts.get("passed") == Some(&files.len());
    println!(
        "{}",
        json!({"files":files.len(),"expected_files":full.then_some(CORPUS_SIZE),"counts":counts,"checked":checked,"ok":ok})
    );
    Ok(if ok {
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
