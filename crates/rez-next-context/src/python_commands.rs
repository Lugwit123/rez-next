//! Fallback evaluation of `commands()` blocks that are real Python.
//!
//! Studio packages do `import os`, read `os.environ`, branch on it, call `textwrap`,
//! even write files. The static rex reader cannot reproduce that, so those blocks are
//! stored verbatim (see `rez_next_package::PY_COMMANDS_MARKER`) and handed to a Python
//! interpreter here — the same thing rez does by being Python.
//!
//! Interpreter resolution: `LUGWIT_PY_COMMANDS_PYTHON` -> `WUWO_PYTHON` -> `python`.

use rez_next_common::RezCoreError;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

const SENTINEL: &str = "##REZ_NEXT_ENV##";
const HELPER: &str = include_str!("python_commands_helper.py");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyEnvOp {
    Set { name: String, value: String },
    Unset { name: String },
    Prepend { name: String, value: String },
    Append { name: String, value: String },
    SetIfEmpty { name: String, value: String },
    Alias { name: String, value: String },
}

fn cache() -> &'static Mutex<HashMap<u64, Vec<PyEnvOp>>> {
    static CACHE: OnceLock<Mutex<HashMap<u64, Vec<PyEnvOp>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn interpreter() -> String {
    // Not REZ_NEXT_*: rez-next folds REZ_<KEY> env vars into its config and would
    // warn about an unknown key on every single invocation.
    std::env::var("LUGWIT_PY_COMMANDS_PYTHON")
        .or_else(|_| std::env::var("WUWO_PYTHON"))
        .unwrap_or_else(|_| "python".to_string())
}

fn work_dir() -> Result<PathBuf, RezCoreError> {
    let dir = std::env::temp_dir().join("rez-next-pycmds");
    std::fs::create_dir_all(&dir)
        .map_err(|error| RezCoreError::PackageParse(format!("python backend: {error}")))?;
    Ok(dir)
}

/// Evaluate the block and return the recorded environment operations, in order.
pub fn eval_commands_block(
    body: &str,
    root: &str,
    name: &str,
    version: Option<&str>,
) -> Result<Vec<PyEnvOp>, RezCoreError> {
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    root.hash(&mut hasher);
    name.hash(&mut hasher);
    version.hash(&mut hasher);
    let key = hasher.finish();

    if let Ok(cache) = cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return Ok(hit.clone());
        }
    }

    let dir = work_dir()?;
    let helper_path = dir.join("python_commands_helper.py");
    let source_path = dir.join(format!("{key}.commands.py"));
    let request_path = dir.join(format!("{key}.request.json"));

    std::fs::write(&helper_path, HELPER)
        .map_err(|error| RezCoreError::PackageParse(format!("python backend: {error}")))?;
    std::fs::write(&source_path, body)
        .map_err(|error| RezCoreError::PackageParse(format!("python backend: {error}")))?;
    let request = serde_json::json!({
        "source_path": source_path.to_string_lossy(),
        "root": root,
        "name": name,
        "version": version.unwrap_or(""),
    });
    std::fs::write(&request_path, request.to_string())
        .map_err(|error| RezCoreError::PackageParse(format!("python backend: {error}")))?;

    let output = Command::new(interpreter())
        .arg(&helper_path)
        .arg(&request_path)
        .output()
        .map_err(|error| {
            RezCoreError::PackageParse(format!(
                "python backend: cannot run `{}` ({error}); set LUGWIT_PY_COMMANDS_PYTHON",
                interpreter()
            ))
        })?;

    if !output.status.success() {
        return Err(RezCoreError::PackageParse(format!(
            "python backend: evaluating commands for {name} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let payload = stdout
        .lines()
        .find(|line| line.starts_with(SENTINEL))
        .map(|line| &line[SENTINEL.len()..])
        .ok_or_else(|| {
            RezCoreError::PackageParse(format!(
                "python backend: no env payload for {name} (stdout: {})",
                stdout.trim()
            ))
        })?;

    let parsed: Vec<serde_json::Value> = serde_json::from_str(payload)
        .map_err(|error| RezCoreError::PackageParse(format!("python backend: {error}")))?;
    let ops = parsed
        .into_iter()
        .filter_map(|item| {
            let op = item.get("op")?.as_str()?.to_string();
            let name = item.get("name")?.as_str()?.to_string();
            let value = item
                .get("value")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            Some(match op.as_str() {
                "set" => PyEnvOp::Set { name, value },
                "unset" => PyEnvOp::Unset { name },
                "prepend" => PyEnvOp::Prepend { name, value },
                "append" => PyEnvOp::Append { name, value },
                "set_if_empty" => PyEnvOp::SetIfEmpty { name, value },
                "alias" => PyEnvOp::Alias { name, value },
                _ => return None,
            })
        })
        .collect::<Vec<PyEnvOp>>();

    if let Ok(mut cache) = cache().lock() {
        cache.insert(key, ops.clone());
    }
    Ok(ops)
}
