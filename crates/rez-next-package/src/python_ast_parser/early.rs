//! Early-bound top-level functions (`@early()` / `@late()`).
//!
//! rez evaluates these with real Python: `requires`, `version`, `variants`, `tools` and
//! friends may be produced by a function that reads `os.environ` and `this.<module var>`.
//! That is outside the literal subset this parser evaluates, so the body is handed to a
//! bundled interpreter - the same interpreter lookup chain the `commands()` python backend
//! uses (`LUGWIT_PY_COMMANDS_PYTHON` -> `eos_PYTHON` -> `python`).
//!
//! Failing closed matters: a package whose `@early()` cannot be evaluated must not be
//! silently loaded with an empty `requires`, because that resolves to the wrong environment.

use crate::python_ast_parser::types::{ParsingContext, PythonValue};
use rez_next_common::RezCoreError;
use std::collections::HashMap;
use std::io::Write;
use std::process::Command;

/// Names rez allows to be defined by an early-bound function.
pub(crate) const EARLY_FIELDS: &[&str] = &[
    "requires",
    "build_requires",
    "private_build_requires",
    "variants",
    "version",
    "tools",
    "plugin_for",
    "help",
    "description",
    "base",
    "relocatable",
    "cachable",
    "hashed_variants",
    "has_plugins",
];

const HARNESS: &str = r#"import json, os, sys
import platform as _platform

ctx_path, fn_path, fn_name = sys.argv[1], sys.argv[2], sys.argv[3]
with open(ctx_path, encoding="utf-8") as handle:
    ctx = json.load(handle)
with open(fn_path, encoding="utf-8") as handle:
    src = handle.read()


class _This(object):
    """Minimal stand-in for rez's `this`: module-level attributes of the package.py."""

    def __init__(self, data):
        object.__setattr__(self, "_data", data)

    def __getattr__(self, name):
        data = object.__getattribute__(self, "_data")
        if name in data:
            return data[name]
        raise AttributeError(name)


def _decorator(*args, **kwargs):
    return lambda fn: fn


# rez's `serialise.default_objects`: without these an early-bound attribute that branches on
# `building` / `testing` / `build_variant_index` dies with NameError instead of resolving.
_DEFAULTS = {
    "building": False,
    "testing": False,
    "build_variant_index": 0,
    "build_variant_requires": [],
}

ns = {
    "os": os,
    "sys": sys,
    "platform": _platform,
    "this": _This(ctx),
    "early": _decorator,
    "late": _decorator,
}
ns.update(_DEFAULTS)
ns.update(ctx)
exec(compile(src, fn_path, "exec"), ns)
print(json.dumps(ns[fn_name]()))
"#;

fn interpreter() -> String {
    for key in ["LUGWIT_PY_COMMANDS_PYTHON", "eos_PYTHON"] {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim().to_string();
            if !value.is_empty() {
                return value;
            }
        }
    }
    "python".to_string()
}

fn to_json(value: &PythonValue) -> serde_json::Value {
    match value {
        PythonValue::String(text) => serde_json::Value::String(text.clone()),
        PythonValue::Integer(number) => serde_json::Value::from(*number),
        PythonValue::Float(number) => serde_json::Value::from(*number),
        PythonValue::Boolean(flag) => serde_json::Value::Bool(*flag),
        PythonValue::None => serde_json::Value::Null,
        PythonValue::List(items) => {
            serde_json::Value::Array(items.iter().map(to_json).collect::<Vec<_>>())
        }
        PythonValue::Dict(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), to_json(item)))
                .collect::<serde_json::Map<_, _>>(),
        ),
        _ => serde_json::Value::Null,
    }
}

fn from_json(value: &serde_json::Value) -> PythonValue {
    match value {
        serde_json::Value::Null => PythonValue::None,
        serde_json::Value::Bool(flag) => PythonValue::Boolean(*flag),
        serde_json::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                PythonValue::Integer(int)
            } else {
                PythonValue::Float(number.as_f64().unwrap_or(0.0))
            }
        }
        serde_json::Value::String(text) => PythonValue::String(text.clone()),
        serde_json::Value::Array(items) => {
            PythonValue::List(items.iter().map(from_json).collect::<Vec<_>>())
        }
        serde_json::Value::Object(entries) => PythonValue::Dict(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), from_json(item)))
                .collect::<HashMap<_, _>>(),
        ),
    }
}

/// Run `func_source` (the `def <name>(...)` block) with real Python and return its result.
pub(crate) fn eval_early_function(
    context: &ParsingContext,
    func_name: &str,
    func_source: &str,
) -> Result<PythonValue, RezCoreError> {
    let python = interpreter();

    let dir = tempfile::TempDir::new()
        .map_err(|e| RezCoreError::PackageParse(format!("temporary dir for @early: {e}")))?;
    let ctx_path = dir.path().join("ctx.json");
    let fn_path = dir.path().join("func.py");
    let harness_path = dir.path().join("harness.py");

    let variables = serde_json::Value::Object(
        context
            .variables
            .iter()
            .filter_map(|(key, value)| match to_json(value) {
                serde_json::Value::Null if !matches!(value, PythonValue::None) => None,
                other => Some((key.clone(), other)),
            })
            .collect::<serde_json::Map<_, _>>(),
    );
    for (path, body) in [
        (&ctx_path, serde_json::to_vec(&variables).unwrap_or_default()),
        (&fn_path, func_source.as_bytes().to_vec()),
        (&harness_path, HARNESS.as_bytes().to_vec()),
    ] {
        let mut file = std::fs::File::create(path)
            .map_err(|e| RezCoreError::PackageParse(format!("write {}: {e}", path.display())))?;
        file.write_all(&body)
            .map_err(|e| RezCoreError::PackageParse(format!("write {}: {e}", path.display())))?;
    }

    let output = Command::new(&python)
        .arg("-I")
        .arg(&harness_path)
        .arg(&ctx_path)
        .arg(&fn_path)
        .arg(func_name)
        .output()
        .map_err(|e| {
            RezCoreError::PackageParse(format!("cannot run {python} for @early() {func_name}: {e}"))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(3).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        return Err(RezCoreError::PackageParse(format!(
            "@early() {func_name}() failed: {}",
            tail.join(" | ")
        )));
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let line = raw
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let parsed: serde_json::Value = serde_json::from_str(line).map_err(|e| {
        RezCoreError::PackageParse(format!(
            "@early() {func_name}() returned something that is not JSON: {e}"
        ))
    })?;
    Ok(from_json(&parsed))
}

/// `this._x + ["y"]` style list of strings.
pub(crate) fn as_string_list(value: &PythonValue, field: &str) -> Result<Vec<String>, RezCoreError> {
    match value {
        PythonValue::List(items) => items
            .iter()
            .map(|item| match item {
                PythonValue::String(text) => Ok(text.clone()),
                other => Err(RezCoreError::PackageParse(format!(
                    "@early() {field}() returned a non-string entry: {other:?}"
                ))),
            })
            .collect(),
        PythonValue::None => Ok(Vec::new()),
        other => Err(RezCoreError::PackageParse(format!(
            "@early() {field}() must return a list, got {other:?}"
        ))),
    }
}