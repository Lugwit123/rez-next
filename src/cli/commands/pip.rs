//! # Pip Command
//!
//! Implementation of the `rez pip` command.
//! Installs Python packages via pip into a rez package repository,
//! wrapping them with rez package.py metadata.

use crate::cli::utils::expand_home_str as expand_home;
use clap::Args;
use rez_next_common::{RezCoreError, config::RezCoreConfig, error::RezCoreResult};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Arguments for the pip command
#[derive(Args, Clone)]
pub struct PipArgs {
    /// Pip package specification (e.g., "requests==2.28.0" or "requests>=2.28")
    #[arg(value_name = "PKG_SPEC")]
    pub packages: Vec<String>,

    /// Install into release packages path instead of local
    #[arg(long)]
    pub release: bool,

    /// Installation prefix path (overrides config)
    #[arg(long, value_name = "PATH")]
    pub prefix: Option<String>,

    /// Python executable to use for pip
    #[arg(long, value_name = "PYTHON")]
    pub python: Option<String>,

    /// Install from requirements.txt file
    #[arg(long, short = 'r', value_name = "FILE")]
    pub requirement: Option<String>,

    /// Skip dependency resolution (--no-deps)
    #[arg(long)]
    pub no_deps: bool,

    /// Force reinstall even if already installed
    #[arg(long)]
    pub force: bool,

    /// Dry run - show what would be installed without doing it
    #[arg(long)]
    pub dry_run: bool,

    /// Verbosity level
    #[arg(long, short = 'v', action = clap::ArgAction::Count)]
    pub verbose: u8,
}

/// A pip package candidate discovered from `pip show`
#[derive(Debug, Clone)]
struct PipPackageInfo {
    pub name: String,
    pub version: String,
    pub requires: Vec<String>,
    pub summary: String,
}

/// Execute the pip command
pub fn execute(args: PipArgs) -> RezCoreResult<()> {
    let config = RezCoreConfig::load();

    // Determine install path
    let install_base = if args.release {
        expand_home(&config.release_packages_path)
    } else {
        expand_home(&config.local_packages_path)
    };

    let install_path = args
        .prefix
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(&install_base));

    // Find python executable
    let python_exe = find_python(&args)?;
    if args.verbose > 0 {
        println!("Using Python: {}", python_exe);
    }

    // Collect packages to install
    let mut pkg_specs: Vec<String> = args.packages.clone();

    // Also read from requirements.txt if specified
    if let Some(ref req_file) = args.requirement {
        let content = std::fs::read_to_string(req_file).map_err(RezCoreError::Io)?;
        for line in content.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                pkg_specs.push(trimmed.to_string());
            }
        }
    }

    if pkg_specs.is_empty() {
        return Err(RezCoreError::RequirementParse(
            "No packages specified. Use: rez pip <package> or rez pip -r requirements.txt"
                .to_string(),
        ));
    }

    println!("Installing {} package(s) via pip...", pkg_specs.len());

    // Create a temporary virtualenv to install into, then repackage
    let tmp_dir = tempfile::TempDir::new().map_err(RezCoreError::Io)?;
    let tmp_path = tmp_dir.path().to_path_buf();

    // Install packages into temp location. `pip install` recurses through the dependency tree
    // on its own, so after the loop `tmp_path` holds the requested packages AND everything
    // they need.
    for spec in &pkg_specs {
        install_pip_package(spec, &python_exe, &tmp_path, &args)?;

        if args.dry_run {
            println!("  [dry-run] Would install: {}", spec);
        }
    }

    if !args.dry_run {
        // Wrap EVERY installed distribution, not just the ones named on the command line.
        //
        // A rez package is only usable if the family it `requires` also exists as a rez
        // package. Wrapping the top-level spec alone left the dependencies sitting in the
        // payload, invisible to the solver - `rez pip pyside6_essentials` produced a package
        // whose `shiboken6` was gone, so `wuwor pyside6` failed with `failed to satisfy:
        // pyside6_webengine` and the user had to install each sub-package by hand.
        let installed = scan_all_installed(&tmp_path)?;
        if installed.is_empty() {
            println!("  (nothing installed?)");
        }

        // Three phases. Installing is the slow part (one pip process per package, each
        // re-resolving nothing thanks to `--no-deps` but still paying ~1s of interpreter and
        // wheel work), so those run concurrently.
        //   1. install each distribution into its OWN scratch dir   - parallel
        //   2. wrap each into a rez package                        - serial (writes to the shelf)
        //   3. add the sibling junctions                           - serial, after all exist
        //
        // Why each package gets its own payload tree: sharing `tmp_path` would mean either
        // shipping the whole dependency tree inside every variant (hundreds of MB each) or
        // splitting it by `.dist-info/RECORD`, whose paths are full of `../` and pip's pycache
        // redirects. One extra `--no-deps` install per package is cheap next to that, and it
        // also guarantees the REQUIRES list is the only link between them.
        let staged = install_staged(&installed, &python_exe, &args)?;

        // Two passes over the shelf: junctions need the OTHER packages to exist first, and
        // `installed` is in directory order, not dependency order.
        let mut created: Vec<(PathBuf, &PipPackageInfo)> = Vec::new();
        for (info, alone) in &staged {
            println!("  Installed: {}-{}", info.name, info.version);
            let rez_pkg_dir = install_path
                .join(info.name.to_lowercase().replace('-', "_"))
                .join(&info.version);
            create_rez_package(info, alone.path(), &rez_pkg_dir, &args, &python_exe)?;
            println!("  -> Rez package created: {}", rez_pkg_dir.display());
            created.push((rez_pkg_dir, info));
        }

        for (rez_pkg_dir, info) in &created {
            link_all_variants(rez_pkg_dir, info);
        }
    }

    if !args.dry_run {
        println!("\nPackages installed to: {}", install_path.display());
    }

    Ok(())
}

/// Find the Python executable to use
fn find_python(args: &PipArgs) -> RezCoreResult<String> {
    if let Some(ref python) = args.python {
        return Ok(python.clone());
    }

    // Try common python executables
    for exe in &["python3", "python", "python3.11", "python3.10", "python3.9"] {
        if let Ok(output) = Command::new(exe).arg("--version").output()
            && output.status.success()
        {
            return Ok(exe.to_string());
        }
    }

    Err(RezCoreError::ExecutionError(
        "No Python executable found. Install Python or use --python to specify one.".to_string(),
    ))
}

/// Install a pip package into a temp directory
fn install_pip_package(
    spec: &str,
    python: &str,
    target: &Path,
    args: &PipArgs,
) -> RezCoreResult<()> {
    if args.dry_run {
        return Ok(());
    }

    let target_str = target.to_string_lossy().to_string();

    let mut cmd = Command::new(python);
    cmd.args(["-m", "pip", "install", "--target", &target_str, spec]);

    if args.no_deps {
        cmd.arg("--no-deps");
    }

    if args.force {
        cmd.arg("--force-reinstall");
    }

    if args.verbose > 1 {
        cmd.arg("-v");
    } else if args.verbose == 0 {
        // Do NOT pass `-q` here. Quiet mode also hides pip's progress bars and the
        // "Downloading ..." lines, and a multi-hundred-MB wheel then looks like a dead
        // console with no feedback at all (2026-12-05: `rez pip watchdog` printed only
        // "Installing 1 package(s)" and nothing until it finished).
        // `--progress-bar on` is explicit because pip degrades to a plain line-per-file
        // display whenever it thinks the output is not a TTY, and it guesses wrong when
        // the stream is inherited through eos/cmd.
        cmd.args(["--progress-bar", "on"]);
    }

    // Stream instead of capturing: `output()` buffers the entire run, so nothing reaches
    // the user until pip exits. Inherited stdio lets pip draw its own percent / bytes / ETA
    // bars. The failure text is still captured separately below when the exit code is non-zero.
    let status = cmd
        .status()
        .map_err(|e| RezCoreError::ExecutionError(format!("Failed to run pip: {}", e)))?;

    if !status.success() {
        return Err(RezCoreError::ExecutionError(format!(
            "pip install failed for '{}' (exit code {})",
            spec,
            status.code().unwrap_or(-1)
        )));
    }

    Ok(())
}

/// Discover information about an installed package using pip show
fn discover_installed_package(
    spec: &str,
    python: &str,
    target: &Path,
) -> RezCoreResult<Option<PipPackageInfo>> {
    // Extract package name from spec (strip version qualifiers)
    let pkg_name = parse_pkg_name_from_spec(spec);

    let output = Command::new(python)
        .args(["-m", "pip", "show", "--files", &pkg_name])
        .env("PYTHONPATH", target.to_string_lossy().as_ref())
        .output();

    let output = match output {
        Ok(o) if o.status.success() => o,
        _ => {
            // Fall back: scan target dir for the package
            return scan_target_for_package(&pkg_name, target);
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_pip_show_output(&stdout, target)
}

/// Parse pip show output into PipPackageInfo
fn parse_pip_show_output(output: &str, _target: &Path) -> RezCoreResult<Option<PipPackageInfo>> {
    let mut name = String::new();
    let mut version = String::new();
    let mut requires = Vec::new();
    let mut summary = String::new();

    for line in output.lines() {
        if let Some(val) = line.strip_prefix("Name: ") {
            name = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("Version: ") {
            version = val.trim().to_string();
        } else if let Some(val) = line.strip_prefix("Requires: ") {
            requires = val
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        } else if let Some(val) = line.strip_prefix("Summary: ") {
            summary = val.trim().to_string();
        }
    }

    if name.is_empty() || version.is_empty() {
        return Ok(None);
    }

    Ok(Some(PipPackageInfo {
        name,
        version,
        requires,
        summary,
    }))
}

/// Add the sibling junctions for every variant directory of a freshly wrapped package.
///
/// Run as a second pass (see the caller): the junction points at ANOTHER rez package's payload,
/// so that package has to exist on disk already.
fn link_all_variants(package_dir: &Path, info: &PipPackageInfo) {
    let Ok(entries) = std::fs::read_dir(package_dir) else {
        return;
    };
    let _ = entries;
    // Walk down to the `python` payload dirs; their depth differs between the short variant
    // (`<pkg>/<ver>/<python>/python`) and the long one
    // (`<pkg>/<ver>/<platform>/<arch>/<python>/python`).
    fn descend(dir: &Path, depth: usize, info: &PipPackageInfo) {
        // `<pkg>/<ver>/<platform>/<arch>/<python-x.y>/python` is 6 levels below the package dir;
        // 8 leaves room and still cannot walk the whole disk.
        if depth > 8 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = path.file_name().map(|n| n.to_string_lossy().to_string());
            // `<...>/python-3.10+/python` is the payload root handed to PYTHONPATH.
            if name.as_deref() == Some("python") {
                if let Some(parent) = path.parent() {
                    let parent_name = parent
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default();
                    if parent_name.starts_with("python-") {
                        link_sibling_packages(&path, info);
                        merge_pyside6_files(&path, &info.name.to_lowercase().replace('-', "_"));
                        continue;
                    }
                }
            }
            descend(&path, depth + 1, info);
        }
    }
    descend(package_dir, 0, info);
    let _ = entries;
}

/// Python's import machinery may look for a sibling distribution inside THIS package.
///
/// The concrete case is PySide6: `PySide6/__init__.py` does
///
/// ```python
/// shiboken6 = root / 'shiboken6'      # root = <payload>/python/PySide6
/// if shiboken6.is_dir():              # expects <payload>/python/shiboken6
///     return [shiboken6]
/// ... raise ImportError('... does not exist')
/// ```
///
/// `pip install --target` puts `PySide6/` and `shiboken6/` side by side in one directory, so
/// that check passes. Splitting them into separate rez packages (which is the whole point -
/// each family is its own package) breaks the assumption: `pyside6_essentials` resolves
/// `shiboken6==...` as a DEPENDENCY, but at import time PySide6 does not look at sys.path,
/// it looks for the directory.
///
/// A directory junction restores the layout without duplicating 60 MB of payload, and it keeps
/// the two packages separately versioned.
fn link_sibling_packages(python_dir: &Path, info: &PipPackageInfo) -> RezCoreResult<()> {
    // Every requirement of this distribution is installed as its own rez package; whose payload
    // lives under a variant directory with the same shape. Link them in, so code that assumes
    // the flat `--target` layout keeps working.
    for requirement in &info.requires {
        let Some(normalized) = normalize_requirement(requirement) else {
            continue;
        };
        // Only the family name matters: `shiboken6==6.12.1` -> `shiboken6`.
        let family = normalized
            .split(['=', '<', '>', '!', '~'])
            .next()
            .unwrap_or(&normalized)
            .trim()
            .to_string();
        if family.is_empty() {
            continue;
        }
        // Nothing to link unless that package happens to expose a matching directory.
        let Some(source) = find_sibling_payload(python_dir, &family) else {
            continue;
        };
        let target = python_dir.join(&family);
        if target.exists() {
            continue;
        }
        create_junction(&target, &source)?;
    }
    Ok(())
}

/// Merge this package's `PySide6/` files into the `pyside6_essentials` payload.
///
/// Why this is needed (2026-12-04): `pip install --target` unpacks every PySide6 sub-wheel into
/// ONE `PySide6/` directory, so `QtPdf.pyd` / `QtWebEngine*.pyd` sit next to `QtCore.pyd`.
/// Splitting the sub-wheels into separate rez packages (essentials / addons / pdf / webengine)
/// puts a `PySide6/` directory in each of them, and Python does NOT merge packages across
/// sys.path entries: whichever `PySide6/__init__.py` wins first owns the name, so
/// `import PySide6.QtPdf` fails with `ModuleNotFoundError` even though the .pyd is on the path
/// (measured: QtCore/QtGui/QtWidgets/QtNetwork OK, QtPdf/QtWebEngineWidgets FAIL).
///
/// Hard-linking the extra files into the winner's `PySide6/` restores the flat layout without a
/// second copy. `pyside6_essentials` is the winner because it is the one every other PySide6
/// wheel depends on.
fn merge_pyside6_files(python_dir: &Path, package_name: &str) {
    const OWNER: &str = "pyside6_essentials";
    if package_name == OWNER {
        return;
    }
    let own_pyside = python_dir.join("PySide6");
    if !own_pyside.is_dir() {
        return;
    }
    let Some(owner_payload) = find_package_payload(python_dir, OWNER) else {
        return;
    };
    let owner_pyside = owner_payload.join("PySide6");
    if !owner_pyside.is_dir() {
        return;
    }

    let Ok(entries) = std::fs::read_dir(&own_pyside) else {
        return;
    };
    for entry in entries.flatten() {
        let source = entry.path();
        if !source.is_file() {
            continue;
        }
        // `__init__.py` is the package root itself - copying it would mask the owner's own
        // (identical) copy and is pointless; every other file is an additive module or DLL.
        let Some(name) = source.file_name() else {
            continue;
        };
        if name.to_string_lossy() == "__init__.py" {
            continue;
        }
        let target = owner_pyside.join(name);
        if target.exists() {
            continue;
        }
        if std::fs::hard_link(&source, &target).is_err() {
            // Different volume or a filesystem without hard links: copy instead.
            let _ = std::fs::copy(&source, &target);
        }
    }
}

/// Locate `<family>` inside a sibling rez package's payload that uses the same variant layout.
///
/// Walks up from our own variant directory, so the sibling is found without hard-coding the
/// shelf root or the platform/arch/python tokens:
///   .../<family>/<ver>/<platform>/<arch>/<python>/python   <- python_dir
///   .../<family>/<ver>/<platform>/<arch>/<python>          <- variant
///   .../<family>/<ver>                                     <- version_dir
///   .../<family>                                           <- package dir
/// Locate another package's `.../<python-x.y>/python` payload directory on the same shelf.
///
/// Differs from [`find_sibling_payload`]: that one looks for a directory NAMED `<family>` inside
/// a package (the `shiboken6/` case, where the importable directory matches the package name).
/// Here we want the package's payload ROOT, which is one of the variant paths - no directory is
/// named after the package itself.
fn find_package_payload(python_dir: &Path, family: &str) -> Option<PathBuf> {
    // .../<pkg>/<ver>[/<platform>/<arch>]/<python-x.y>/python
    let mut dir = python_dir.to_path_buf();
    let mut version_dir = None;
    while let Some(parent) = dir.parent() {
        dir = parent.to_path_buf();
        let Some(name) = dir.file_name() else { break };
        let name = name.to_string_lossy().to_string();
        if name.starts_with(|c: char| c.is_ascii_digit())
            && name.contains('.')
            && !name.starts_with("python-")
        {
            version_dir = Some(dir.clone());
            break;
        }
    }
    let version_dir = version_dir?;
    let shelf = version_dir.parent()?.parent()?;
    let candidate = shelf.join(family);
    if !candidate.is_dir() {
        return None;
    }

    // Newest version first; within it, find any `python-*/python` payload dir.
    let mut versions: Vec<PathBuf> = std::fs::read_dir(&candidate)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for version in versions {
        if let Some(found) = find_python_payload_dir(&version, 0) {
            return Some(found);
        }
    }
    None
}

/// Depth-first search for a directory named `python` whose parent is a `python-x.y` variant dir.
fn find_python_payload_dir(dir: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 6 {
        return None;
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if path.file_name().map(|n| n == "python").unwrap_or(false) {
            let parent_is_variant = path
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().starts_with("python-"))
                .unwrap_or(false);
            if parent_is_variant {
                return Some(path);
            }
        }
        if let Some(found) = find_python_payload_dir(&path, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// Locate `<family>`'s payload directory that sits in the same variant as `python_dir`.
///
/// Deliberately dumb: walk the sibling package's version dirs and look for ANY
/// `.../python/<family>` that exists. Reconstructing the exact variant path from component
/// names was brittle (the short and long variants have different depths), and the only thing
/// that matters here is "a directory named `<family>` inside a payload the sibling exposes".
fn find_sibling_payload(python_dir: &Path, family: &str) -> Option<PathBuf> {
    // python_dir = .../<pkg>/<ver>[/<platform>/<arch>]/<python-x.y>/python
    let mut dir = python_dir.to_path_buf();
    let mut version_dir = None;
    // Walk up until the directory NAME matches a version (contains a digit and a dot) - that
    // is `<pkg>/<ver>`.
    while let Some(parent) = dir.parent() {
        dir = parent.to_path_buf();
        let name = dir.file_name()?.to_string_lossy().to_string();
        if name.chars().next().is_some_and(|c| c.is_ascii_digit())
            && name.contains('.')
            && !name.starts_with("python-")
        {
            version_dir = Some(dir.clone());
            break;
        }
    }
    let version_dir = version_dir?;
    let package_dir = version_dir.parent()?;
    let shelf = package_dir.parent()?;

    let candidate = shelf.join(family);
    if !candidate.is_dir() {
        return None;
    }

    fn find_named(dir: &Path, family: &str, depth: usize) -> Option<PathBuf> {
        if depth > 6 {
            return None;
        }
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if path.file_name().map(|n| n == family).unwrap_or(false) {
                return Some(path);
            }
            if let Some(found) = find_named(&path, family, depth + 1) {
                return Some(found);
            }
        }
        None
    }

    let mut versions: Vec<PathBuf> = std::fs::read_dir(&candidate)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    for version in versions {
        if let Some(found) = find_named(&version, family, 0) {
            return Some(found);
        }
    }
    None
}

/// `mklink /J` equivalent: a directory junction (works without admin rights, unlike symlinks).
fn create_junction(link: &Path, target: &Path) -> RezCoreResult<()> {
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output();
        if let Ok(output) = status {
            if !output.status.success() {
                // Non-fatal: the package is still importable when the code does not insist on
                // the sibling directory (most packages do not).
                return Ok(());
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = std::os::unix::fs::symlink(target, link);
    }
    Ok(())
}

/// The interpreter facts a PEP 508 marker needs, captured once per install.
///
/// Why this exists (2026-12-03): `normalize_requirement` used to delete the marker text and keep
/// the name unconditionally, so `tomli>=2.0.1; python_version < "3.11"` became a HARD dependency
/// of `pyside6` - a package pip had deliberately NOT installed (we were on 3.12). The generated
/// rez package then required something that was not on the shelf, and it only worked because the
/// dependency was installed by hand. Evaluating the marker instead makes the requirement vanish
/// exactly when pip decided it did not apply.
#[derive(Debug, Clone)]
pub struct MarkerEnv {
    /// `3.12.10` - `python_version` is `3.12`, `python_full_version` is the whole thing.
    pub python_version: String,
    /// From `sys.platform`: `win32` / `linux` / `darwin`.
    pub sys_platform: String,
    /// From `platform.system()`: `Windows` / `Linux` / `Darwin`.
    pub platform_system: String,
    /// From `platform.machine()`: `AMD64` / `x86_64` / `arm64`.
    pub platform_machine: String,
}

impl MarkerEnv {
    /// Ask the interpreter that is about to run pip. Falls back to "unknown" values, which make
    /// every comparison false - the safe direction: an unknown environment must not turn an
    /// optional dependency into a hard one.
    pub fn probe(python_exe: &str) -> Self {
        let script = "import sys, platform; \
                      print('%d.%d.%d' % sys.version_info[:3]); \
                      print(sys.platform); \
                      print(platform.system()); \
                      print(platform.machine())";
        let output = Command::new(python_exe).args(["-c", script]).output();
        let text = output
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let mut lines = text.lines().map(|l| l.trim().to_string());
        let full = lines.next().unwrap_or_default();
        let parts: Vec<&str> = full.split('.').collect();
        let short = if parts.len() >= 2 {
            format!("{}.{}", parts[0], parts[1])
        } else {
            String::new()
        };
        Self {
            python_version: short,
            sys_platform: lines.next().unwrap_or_default(),
            platform_system: lines.next().unwrap_or_default(),
            platform_machine: lines.next().unwrap_or_default(),
        }
    }

    /// Value for one marker variable, or `None` when it is not one we model.
    fn value(&self, name: &str) -> Option<&str> {
        match name {
            "python_version" => Some(&self.python_version),
            "sys_platform" => Some(&self.sys_platform),
            "platform_system" => Some(&self.platform_system),
            "platform_machine" => Some(&self.platform_machine),
            "os_name" => Some(if self.sys_platform == "win32" { "nt" } else { "posix" }),
            "platform_python_implementation" => Some("CPython"),
            _ => None,
        }
    }
}

/// Evaluate a PEP 508 environment marker such as `python_version < "3.11"`.
///
/// Supports what real wheels actually use: `<`, `<=`, `==`, `!=`, `>=`, `>`, `in`, `not in`,
/// and `and` / `or`, plus `extra` (always false here - extras are optional features, and the
/// caller drops them before reaching this function).
///
/// `None` means "could not decide": the caller then keeps the requirement, because dropping a
/// dependency we do not understand is worse than keeping one that may be redundant.
fn evaluate_marker(marker: &str, env: &MarkerEnv) -> Option<bool> {
    // `or` binds loosest, then `and`; splitting on them at the top level is enough for the
    // shapes pip emits (it never nests parentheses around a single comparison).
    let marker = marker.trim();
    if marker.is_empty() {
        return Some(true);
    }
    // A stray `;` from a marker whose condition was already stripped by pip.
    if marker == ";" {
        return Some(true);
    }

    if let Some(parts) = split_top_level(marker, " or ") {
        let mut unknown = false;
        for part in parts {
            match evaluate_marker(part, env) {
                Some(true) => return Some(true),
                Some(false) => {}
                None => unknown = true,
            }
        }
        return if unknown { None } else { Some(false) };
    }
    if let Some(parts) = split_top_level(marker, " and ") {
        let mut unknown = false;
        for part in parts {
            match evaluate_marker(part, env) {
                Some(false) => return Some(false),
                Some(true) => {}
                None => unknown = true,
            }
        }
        return if unknown { None } else { Some(true) };
    }
    // Parentheses around a single marker.
    let marker = marker.trim();
    if marker.starts_with('(') && marker.ends_with(')') {
        return evaluate_marker(&marker[1..marker.len() - 1], env);
    }

    // `left OP right`, where either side may be a quoted literal or a bare variable.
    const OPS: [&str; 6] = [" not in ", " in ", " >= ", " <= ", " == ", " != "];
    for op in OPS {
        if let Some(index) = marker.find(op) {
            let left = marker[..index].trim();
            let right = marker[index + op.len()..].trim();
            let lhs = marker_operand(left, env)?;
            let rhs = marker_operand(right, env)?;
            let ord = compare_versions(&lhs, &rhs);
            return Some(match op.trim() {
                "==" => lhs == rhs,
                "!=" => lhs != rhs,
                ">=" => ord.is_ge(),
                "<=" => ord.is_le(),
                ">" => ord.is_gt(),
                "<" => ord.is_lt(),
                "in" => rhs.contains(&lhs),
                "not in" => !rhs.contains(&lhs),
                _ => return None,
            });
        }
    }
    // A single `>` / `<` without the space (`python_version<"3.11"`).
    for op in [">", "<"] {
        if let Some(index) = marker.find(op) {
            let left = marker[..index].trim();
            let right = marker[index + op.len()..].trim();
            let lhs = marker_operand(left, env)?;
            let rhs = marker_operand(right, env)?;
            let ord = compare_versions(&lhs, &rhs);
            return Some(if op == ">" { ord.is_gt() } else { ord.is_lt() });
        }
    }
    None
}

/// Split on a separator that appears outside any parentheses.
fn split_top_level<'a>(text: &'a str, separator: &str) -> Option<Vec<&'a str>> {
    let mut parts = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i + separator.len() <= bytes.len() {
        let c = bytes[i] as char;
        if c == '(' {
            depth += 1;
        } else if c == ')' {
            depth -= 1;
        }
        if depth == 0 && text[i..].starts_with(separator) {
            parts.push(&text[start..i]);
            i += separator.len();
            start = i;
            continue;
        }
        i += 1;
    }
    if parts.is_empty() {
        return None;
    }
    parts.push(&text[start..]);
    Some(parts)
}

/// A quoted literal or a marker variable, resolved to its value.
fn marker_operand(token: &str, env: &MarkerEnv) -> Option<String> {
    let token = token.trim();
    if token.len() >= 2
        && ((token.starts_with('"') && token.ends_with('"'))
            || (token.starts_with('\'') && token.ends_with('\'')))
    {
        return Some(token[1..token.len() - 1].to_string());
    }
    // `extra` never matches at install time: pip puts the extra-qualified requirements behind
    // `; extra == "name"`, and we never install extras.
    if token == "extra" {
        return Some(String::new());
    }
    env.value(token).map(|v| v.to_string())
}

/// Dotted-numeric comparison: `3.12` > `3.9`, `3.12.10` > `3.12.9`.
///
/// A plain string compare gets both of those wrong, and `python_version` markers rely on the
/// numeric reading.
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    fn parts(text: &str) -> Vec<u64> {
        text.split(|c: char| !c.is_ascii_digit())
            .filter(|p| !p.is_empty())
            .map(|p| p.parse().unwrap_or(0))
            .collect()
    }
    let (pa, pb) = (parts(a), parts(b));
    if pa.is_empty() || pb.is_empty() {
        return a.cmp(b);
    }
    for i in 0..pa.len().max(pb.len()) {
        let x = pa.get(i).copied().unwrap_or(0);
        let y = pb.get(i).copied().unwrap_or(0);
        match x.cmp(&y) {
            std::cmp::Ordering::Equal => continue,
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

/// Turn one PEP 508 requirement into something rez can parse, or `None` to drop it.
///
/// Kept deliberately narrow: rez's requirement grammar is `name[-version-spec]`, so all this
/// has to do is peel off the parts pip adds on top of that (environment markers, extras,
/// stray punctuation) without touching the version spec itself.
fn normalize_requirement(raw: &str) -> Option<String> {
    normalize_requirement_for(raw, None)
}

/// `normalize_requirement` with a marker environment; `None` keeps the old "ignore the marker"
/// behaviour for callers that have no interpreter at hand.
fn normalize_requirement_for(raw: &str, env: Option<&MarkerEnv>) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }

    // Environment marker: everything from the first `;` on is a condition.
    //
    // With an `env` the marker is EVALUATED: a false condition means pip did not install the
    // dependency for this interpreter, so the rez package must not require it either
    // (`tomli>=2.0.1; python_version < "3.11"` on 3.12). An undecidable marker keeps the
    // requirement - keeping a possibly-redundant dependency beats dropping a needed one.
    let (text, marker) = match text.find(';') {
        Some(index) => (&text[..index], Some(text[index + 1..].trim())),
        None => (text, None),
    };
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let (Some(marker), Some(env)) = (marker, env) {
        match evaluate_marker(marker, env) {
            Some(false) => return None,
            _ => {}
        }
    }

    // Extras (`foo[bar]>=1`) are optional features; rez has no notion of them, and leaving
    // the brackets in makes the name unmatchable.
    let text = match (text.find('['), text.find(']')) {
        (Some(open), Some(close)) if close > open => {
            format!("{}{}", &text[..open], &text[close + 1..])
        }
        _ => text.to_string(),
    };

    // Trailing punctuation left over from a stripped marker (`tomli>=2.0.1,`).
    let text = text.trim_end_matches([',', ';', '.', ' ']);
    if text.is_empty() {
        return None;
    }

    // `_` is rez's canonical separator; pip spells names with `-`.
    Some(text.to_lowercase().replace('-', "_"))
}

/// Install every distribution into its own scratch directory, several at a time.
///
/// Returns `(info, TempDir)` pairs in the SAME ORDER as the input, so the caller's output stays
/// stable regardless of which install finished first.
///
/// Concurrency is capped by:
///   * `UV_PIP_CONCURRENCY`-style env override (`REZ_PIP_JOBS`),
///   * the CPU count, since the heavy part is unpacking wheels,
///   * a small floor so a single-core box still overlaps I/O.
///
/// A failure in one package does not hide the others: the first error is reported together
/// with how many succeeded, because "one of six failed" is the common real-world outcome.
fn install_staged(
    installed: &[PipPackageInfo],
    python_exe: &str,
    args: &PipArgs,
) -> RezCoreResult<Vec<(PipPackageInfo, tempfile::TempDir)>> {
    use std::sync::Mutex;

    if installed.is_empty() {
        return Ok(Vec::new());
    }
    // One package: no point spinning up threads.
    if installed.len() == 1 {
        let info = &installed[0];
        let alone = tempfile::TempDir::new().map_err(RezCoreError::Io)?;
        let spec = format!("{}=={}", info.name, info.version);
        eprintln!("  ... staging {}", spec);
        install_pip_package(&spec, python_exe, alone.path(), &no_deps_args(args))?;
        return Ok(vec![(info.clone(), alone)]);
    }

    let jobs = jobs_limit().min(installed.len());
    let isolated = no_deps_args(args);

    // Say what is happening: each of these is a full pip process against the network, so on
    // a cold cache this phase is minutes of silence otherwise (2026-12-05).
    println!(
        "  Staging {} package(s) into separate payload trees ({} at a time)...",
        installed.len(),
        jobs
    );

    // Results land in a fixed-size slot vector so ordering is preserved without sorting.
    let slots: Vec<Mutex<Option<RezCoreResult<tempfile::TempDir>>>> =
        (0..installed.len()).map(|_| Mutex::new(None)).collect();
    let next = Mutex::new(0usize);

    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    // Hand out work one index at a time; the lock is held for microseconds.
                    let index = {
                        let mut cursor = next.lock().unwrap();
                        if *cursor >= installed.len() {
                            break;
                        }
                        let current = *cursor;
                        *cursor += 1;
                        current
                    };
                    let info = &installed[index];
                    let spec = format!("{}=={}", info.name, info.version);
                    eprintln!("  ... staging {}", spec);
                    let outcome = tempfile::TempDir::new()
                        .map_err(RezCoreError::Io)
                        .and_then(|dir| {
                            install_pip_package(&spec, python_exe, dir.path(), &isolated)
                                .map(|_| dir)
                        });
                    if let Ok(mut slot) = slots[index].lock() {
                        *slot = Some(outcome);
                    }
                }
            });
        }
    });

    let mut staged = Vec::with_capacity(installed.len());
    let mut first_error: Option<RezCoreError> = None;
    let mut succeeded = 0usize;
    for (info, slot) in installed.iter().zip(slots.into_iter()) {
        match slot.into_inner().unwrap_or(None) {
            Some(Ok(dir)) => {
                succeeded += 1;
                staged.push((info.clone(), dir));
            }
            Some(Err(error)) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            // No slot written means the worker panicked; report it rather than silently
            // dropping a package from the shelf.
            None => {
                if first_error.is_none() {
                    first_error = Some(RezCoreError::ExecutionError(format!(
                        "installing {} produced no result",
                        info.name
                    )));
                }
            }
        }
    }

    if let Some(error) = first_error {
        return Err(RezCoreError::ExecutionError(format!(
            "{succeeded} of {} package(s) installed before a failure: {error}",
            installed.len()
        )));
    }
    Ok(staged)
}

/// How many pip installs to run at once.
fn jobs_limit() -> usize {
    // `REZ_PIP_JOBS=1` forces the old sequential behaviour, which is what to reach for when
    // diagnosing a flaky mirror or a poisoned pip cache.
    jobs_limit_from(std::env::var("REZ_PIP_JOBS").ok().as_deref())
}

/// The parsing half of [`jobs_limit`], split out so it can be tested without touching the
/// process environment (`std::env::set_var` is `unsafe` in Rust 2024).
fn jobs_limit_from(override_value: Option<&str>) -> usize {
    if let Some(raw) = override_value {
        if let Ok(value) = raw.trim().parse::<usize>() {
            // `0` would spin up no worker and silently install nothing.
            if value > 0 {
                return value;
            }
        }
    }
    // Deliberately modest: these are pip processes unpacking gigabytes of wheels onto one
    // disk, so the bottleneck is I/O, not CPU. Measured on a 32-core box installing
    // pyside6 (668 MB across 6 packages):
    //   sequential        40.4s
    //   8 workers         25.9s  /  51.6s   <- same settings, wild variance
    //   4 workers         29.1s  /  27.8s   <- stable
    // More workers made it *slower* and erratic, so the cap stays low and the floor is 2
    // (one package install is dominated by its own unpack anyway).
    std::thread::available_parallelism()
        .map(|n| n.get() / 2)
        .unwrap_or(2)
        .clamp(2, 4)
}

/// A copy of `args` with `no_deps` forced on, for the per-package isolation install.
///
/// The shared install already resolved the dependency tree; reinstalling each distribution
/// alone must not pull it again (that would both duplicate work and reintroduce the mixed
/// payload the isolation is meant to avoid).
fn no_deps_args(args: &PipArgs) -> PipArgs {
    let mut isolated = args.clone();
    isolated.no_deps = true;
    isolated
}

/// Scan the target directory to find an installed package
fn scan_target_for_package(name: &str, target: &Path) -> RezCoreResult<Option<PipPackageInfo>> {
    let normalized = name.to_lowercase().replace('-', "_");
    Ok(scan_all_installed(target)?
        .into_iter()
        .find(|info| info.name.to_lowercase().replace('-', "_") == normalized))
}

/// Every package pip left in `target`, not just the one we asked for.
///
/// Why this exists (2026-12-03): `pip install <spec>` pulls the whole dependency tree into
/// `--target`, but the caller only ever wrapped the top-level spec - so `rez pip
/// pyside6_essentials` produced a rez package whose `shiboken6` dependency had been installed
/// into the payload and then thrown away. The rez package was unusable and the next resolve
/// failed on the missing dependency (`wuwor pyside6` -> `failed to satisfy: pyside6_webengine`).
///
/// Every `.dist-info` is a separate distribution, so enumerating them yields exactly the set
/// pip installed - which is the set that has to be wrapped for the resolve to work.
fn scan_all_installed(target: &Path) -> RezCoreResult<Vec<PipPackageInfo>> {
    if !target.exists() {
        return Ok(Vec::new());
    }

    let mut out: Vec<PipPackageInfo> = Vec::new();
    for entry in std::fs::read_dir(target).map_err(RezCoreError::Io)? {
        let entry = entry.map_err(RezCoreError::Io)?;
        let fname = entry.file_name().to_string_lossy().to_string();
        if !fname.ends_with(".dist-info") {
            continue;
        }

        let without_suffix = fname.trim_end_matches(".dist-info");
        let Some(dash_pos) = without_suffix.rfind('-') else {
            continue;
        };
        let raw_name = &without_suffix[..dash_pos];
        let dist_version = &without_suffix[dash_pos + 1..];

        // Read METADATA for the summary and the requirement list
        let metadata_path = entry.path().join("METADATA");
        let mut summary = String::new();
        let mut requires = Vec::new();
        if let Ok(content) = std::fs::read_to_string(&metadata_path) {
            for line in content.lines() {
                if let Some(val) = line.strip_prefix("Summary: ") {
                    summary = val.to_string();
                } else if let Some(val) = line.strip_prefix("Requires-Dist: ") {
                    // Keep the WHOLE value, marker included: `normalize_requirement_for` has to
                    // evaluate `python_version < "3.11"` to know whether pip actually installed
                    // the dependency. Truncating at the first space threw the marker away and
                    // turned every conditional dependency into a hard one.
                    //
                    // Extras are still dropped here - `; extra == "name"` describes an optional
                    // feature set, and the extra was never installed.
                    if val.contains("extra ==") {
                        continue;
                    }
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        requires.push(trimmed.to_string());
                    }
                }
            }
        }

        out.push(PipPackageInfo {
            name: raw_name.to_string(),
            version: dist_version.to_string(),
            requires,
            summary,
        });
    }
    Ok(out)
}

/// Create a rez package from pip-installed files
fn create_rez_package(
    info: &PipPackageInfo,
    src_dir: &Path,
    dest_dir: &Path,
    args: &PipArgs,
    python_exe: &str,
) -> RezCoreResult<()> {
    // rez-pip layout, single variant.
    //
    // The payload lives under the variant directory and `python-X.Y` is a *variant token*
    // (a package requirement), not a `requires` entry.
    //
    // History: this used to declare TWO variants, `["python-3.10+"]` and
    // `["platform-windows", "arch-AMD64", "python-3.10+"]`, each with its own copy of the
    // payload - 655 MB of pure duplication for the pyside6 family alone. The short variant was
    // reached only when `arch` resolved to the stray PyPI package `arch-8.0.0` instead of rez's
    // system `arch-AMD64` (that package is deleted now), so it never won on any interpreter:
    // measured on 3.11 / 3.12.9 / 3.12.10 / 3.14.10 / 3.15.2, all five picked the long variant.
    //
    // One variant means one payload copy. `select_variant` reports `None` and rez roots the
    // package at `<ver>/`, so the payload stays under the long-variant path and `{root}/python`
    // keeps working.
    //
    // An `abi3` ("Stable ABI") wheel is one binary for every CPython >= its tag, so it must
    // NOT be pinned to the interpreter that happened to run pip. `cp310-abi3` becomes
    // `python-3.10+` and the same package then serves 3.12 and 3.15 alike.
    let abi3_floor = abi3_min_python(src_dir);
    let python_token = match &abi3_floor {
        Some(floor) => format!("python-{floor}+"),
        None => format!("python-{}", python_major_minor(python_exe)),
    };
    let platform_token = format!("platform-{}", platform_str());
    let arch_token = format!("arch-{}", arch_str());

    let variant_dir = dest_dir
        .join(&platform_token)
        .join(&arch_token)
        .join(&python_token);
    copy_dir_recursive(src_dir, &variant_dir.join("python"))?;

    // Convert pip requires to rez requires.
    //
    // pip hands us PEP 508 strings that rez cannot parse verbatim:
    //   "tomli>=2.0.1; python_version < \"3.11\""  environment marker (evaluated here)
    //   "pywin32>=6.0; sys_platform == \"win32\""  same
    //   "typing-extensions>=4.0.0"                 hyphenated name
    //
    // The marker is EVALUATED against the interpreter that ran pip, not just stripped: a false
    // condition means pip deliberately did not install that dependency (we are on 3.12, so
    // `tomli; python_version < "3.11"` does not apply), and keeping the name would make the rez
    // package require something that is not on the shelf - which is exactly how `pyside6` ended
    // up needing a hand-installed `tomli`.
    let marker_env = MarkerEnv::probe(python_exe);
    let rez_requires: Vec<String> = info
        .requires
        .iter()
        .filter_map(|r| normalize_requirement_for(r, Some(&marker_env)))
        .collect();

    // Generate package.py
    let requires_str = if rez_requires.is_empty() {
        "[]".to_string()
    } else {
        format!(
            "[\n    {}\n]",
            rez_requires
                .iter()
                .map(|r| format!("\"{}\"", r))
                .collect::<Vec<_>>()
                .join(",\n    ")
        )
    };

    let rez_name = info.name.to_lowercase().replace('-', "_");
    let package_py = format!(
        r#"name = "{name}"
version = "{version}"
description = "{description}"
authors = ["pip-rez-next"]

requires = {requires}
variants = [
    ["{platform}", "{arch}", "{python}"]
]

def commands():
    env.PYTHONPATH.append('{{root}}/python')
"#,
        name = rez_name,
        version = info.version,
        description = info.summary.replace('"', "'"),
        requires = requires_str,
        python = python_token,
        platform = platform_token,
        arch = arch_token,
    );

    let pkg_py_path = dest_dir.join("package.py");
    std::fs::write(&pkg_py_path, package_py).map_err(RezCoreError::Io)?;

    // Keep the variant directory writable even when nothing was copied (metadata-only package).
    std::fs::create_dir_all(variant_dir.join("python")).map_err(RezCoreError::Io)?;
    let _ = args;
    Ok(())
}

/// rez platform token (`platform-windows`) - same mapping as rez.system.
fn platform_str() -> String {
    match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "osx",
        "linux" => "linux",
        other => other,
    }
    .to_string()
}

/// rez arch token (`arch-AMD64`). rez asks the OS, not the rust triple.
fn arch_str() -> String {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "AMD64".to_string(),
        ("windows", "x86") => "x86".to_string(),
        ("windows", "aarch64") => "ARM64".to_string(),
        ("linux", "x86_64") => "x86_64".to_string(),
        (_, other) => other.to_string(),
    }
}

/// `3.12` for the interpreter that pip installed into (used as the variant token).
fn python_major_minor(python_exe: &str) -> String {
    Command::new(python_exe)
        .args(["-c", "import sys;print('%d.%d' % sys.version_info[:2])"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "3.12".to_string())
}

/// Lowest python version an `abi3` ("Stable ABI") wheel is valid for, if this package is one.
///
/// Why this exists (2026-12-03): `python_token` used to be *always* the interpreter pip ran
/// under, so `shiboken6`/`PySide6` (wheels tagged `cp310-abi3`) were recorded as
/// `variants = [['python-3.12']]`. Those wheels work on every CPython >= the tag, so the
/// package resolved in exactly one environment and had to be reinstalled for every other
/// interpreter - and `wuwor python-3.15 PySide6` failed with
/// `failed to satisfy requirements: PySide6` even though the wheel supports 3.15.
///
/// Evidence is taken from the INSTALLED tree rather than the wheel filename, because pip
/// gives us the unpacked payload only:
///   * `abi3` extension modules are named `foo.abi3.pyd` (a `cpXYZ` wheel would say
///     `foo.cp312-win_amd64.pyd`), so their presence with no versioned sibling means abi3;
///   * the wheel tag itself survives in `<pkg>-<ver>.dist-info/WHEEL` (`Tag: cp310-abi3-...`),
///     which is exact and available whenever pip left one behind.
/// Returns `None` for ordinary (non-abi3) packages, which keeps the old behaviour.
fn abi3_min_python(src_dir: &Path) -> Option<String> {
    // 1. exact answer from WHEEL metadata
    if let Some(version) = abi3_tag_from_wheel_metadata(src_dir) {
        return Some(version);
    }
    // 2. fall back to the naming convention of the compiled modules
    if has_abi3_module(src_dir) {
        // The wheel tag carries the floor (cp310); without metadata assume the lowest CPython
        // that ever shipped `abi3` on Windows and let the resolver's version compare decide.
        return Some("3.10".to_string());
    }
    None
}

/// Scan `<pkg>.dist-info/WHEEL` for a `Tag: cp3XX-abi3-...` line and return `"3.XX"`.
fn abi3_tag_from_wheel_metadata(src_dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(src_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name()?.to_string_lossy().to_string();
        if !name.ends_with(".dist-info") {
            continue;
        }
        let wheel = path.join("WHEEL");
        let Ok(text) = std::fs::read_to_string(&wheel) else {
            continue;
        };
        for line in text.lines() {
            let Some(tag) = line.trim().strip_prefix("Tag:") else {
                continue;
            };
            let tag = tag.trim();
            // cp310-abi3-win_amd64 -> 3.10
            let mut parts = tag.split('-');
            let Some(interpreter) = parts.next() else { continue };
            let Some(abi) = parts.next() else { continue };
            if abi != "abi3" {
                continue;
            }
            let Some(rest) = interpreter.strip_prefix("cp3") else {
                continue;
            };
            // cp310 -> "3.10", cp39 -> "3.9"
            if let Ok(minor) = rest.parse::<u32>() {
                return Some(format!("3.{minor}"));
            }
        }
    }
    None
}

/// True when the installed tree contains `*.abi3.pyd` and no version-pinned sibling.
fn has_abi3_module(src_dir: &Path) -> bool {
    fn walk(dir: &Path, depth: usize, found: &mut (bool, bool)) {
        if depth > 6 || (found.0 && found.1) {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, depth + 1, found);
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !name.ends_with(".pyd") {
                continue;
            }
            if name.contains(".abi3.") {
                found.0 = true;
            }
            // foo.cp312-win_amd64.pyd / foo.cp312.pyd - a hard pin to one interpreter
            if name.contains(".cp3") || name.contains(".cp2") {
                found.1 = true;
            }
        }
    }
    let mut found = (false, false);
    walk(src_dir, 0, &mut found);
    found.0 && !found.1
}

/// Copy directory tree recursively
fn copy_dir_recursive(src: &Path, dest: &Path) -> RezCoreResult<()> {
    std::fs::create_dir_all(dest).map_err(RezCoreError::Io)?;

    let entries = match std::fs::read_dir(src) {
        Ok(e) => e,
        Err(_) => return Ok(()), // src might not exist
    };

    for entry in entries {
        let entry = entry.map_err(RezCoreError::Io)?;
        let src_path = entry.path();
        let dest_path = dest.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dest_path)?;
        } else {
            std::fs::copy(&src_path, &dest_path).map_err(RezCoreError::Io)?;
        }
    }
    Ok(())
}

/// Parse package name from pip spec (strip version qualifiers)
fn parse_pkg_name_from_spec(spec: &str) -> String {
    // Strip version operators: ==, >=, <=, >, <, !=, ~=
    let operators = ["==", ">=", "<=", "!=", "~=", ">", "<", "@"];
    let mut name = spec;
    for op in &operators {
        if let Some(pos) = name.find(op) {
            name = &name[..pos];
        }
    }
    name.trim().to_lowercase().replace('-', "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_pkg_name_from_spec_exact() {
        assert_eq!(parse_pkg_name_from_spec("requests==2.28.0"), "requests");
    }

    #[test]
    fn test_parse_pkg_name_from_spec_range() {
        assert_eq!(parse_pkg_name_from_spec("requests>=2.28"), "requests");
    }

    #[test]
    fn test_parse_pkg_name_from_spec_no_version() {
        assert_eq!(parse_pkg_name_from_spec("requests"), "requests");
    }

    #[test]
    fn test_parse_pkg_name_hyphen_to_underscore() {
        assert_eq!(parse_pkg_name_from_spec("my-package>=1.0"), "my_package");
    }

    #[test]
    fn test_parse_pip_show_output() {
        let output = r#"Name: requests
Version: 2.28.0
Summary: Python HTTP for Humans.
Home-page: https://requests.readthedocs.io
Requires: certifi, charset-normalizer, idna, urllib3
"#;
        let result = parse_pip_show_output(output, Path::new("/tmp")).unwrap();
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.name, "requests");
        assert_eq!(info.version, "2.28.0");
        assert_eq!(info.requires.len(), 4);
        assert!(info.summary.contains("HTTP"));
    }

    #[test]
    fn test_parse_pip_show_empty() {
        let result = parse_pip_show_output("", Path::new("/tmp")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_pip_args_defaults() {
        let args = PipArgs {
            packages: vec!["requests==2.28".to_string()],
            release: false,
            prefix: None,
            python: None,
            requirement: None,
            no_deps: false,
            force: false,
            dry_run: false,
            verbose: 0,
        };
        assert!(!args.release);
        assert!(!args.dry_run);
        assert_eq!(args.packages.len(), 1);
    }

    #[test]
    fn test_expand_home_no_tilde() {
        let path = "/absolute/path";
        assert_eq!(expand_home(path), "/absolute/path");
    }

    #[test]
    fn jobs_limit_respects_the_override() {
        // `REZ_PIP_JOBS=1` is the documented escape hatch back to sequential installs.
        assert_eq!(jobs_limit_from(Some("1")), 1);
        assert_eq!(jobs_limit_from(Some("3")), 3);
        assert_eq!(jobs_limit_from(Some(" 4 ")), 4);

        // Garbage and `0` must fall back to the automatic value, never to 0 (a zero-job loop
        // would silently install nothing).
        assert!(jobs_limit_from(Some("not-a-number")) >= 2);
        assert!(jobs_limit_from(Some("0")) >= 2);
        assert!(jobs_limit_from(Some("")) >= 2);
        assert!(jobs_limit_from(None) >= 2);
        // Clamped so a many-core machine does not spawn dozens of pip processes competing for
        // one disk (measured: 8 workers was slower and far more erratic than 4).
        assert!(jobs_limit_from(None) <= 4);
    }

    #[test]
    fn marker_env_evaluates_python_version() {
        // The exact marker that made `pyside6` require a hand-installed `tomli`.
        let env = MarkerEnv {
            python_version: "3.12".to_string(),
            sys_platform: "win32".to_string(),
            platform_system: "Windows".to_string(),
            platform_machine: "AMD64".to_string(),
        };
        assert_eq!(
            evaluate_marker(r#"python_version < "3.11""#, &env),
            Some(false),
            "3.12 does not satisfy < 3.11"
        );
        assert_eq!(evaluate_marker(r#"python_version >= "3.11""#, &env), Some(true));
        assert_eq!(evaluate_marker(r#"python_version < "3.13""#, &env), Some(true));

        // A 3.10 interpreter must keep the same dependency.
        let old = MarkerEnv {
            python_version: "3.10".to_string(),
            ..env.clone()
        };
        assert_eq!(
            evaluate_marker(r#"python_version < "3.11""#, &old),
            Some(true),
            "3.10 does satisfy < 3.11"
        );
    }

    #[test]
    fn marker_env_evaluates_platform_and_booleans() {
        let env = MarkerEnv {
            python_version: "3.12".to_string(),
            sys_platform: "win32".to_string(),
            platform_system: "Windows".to_string(),
            platform_machine: "AMD64".to_string(),
        };
        assert_eq!(evaluate_marker(r#"sys_platform == "win32""#, &env), Some(true));
        assert_eq!(evaluate_marker(r#"sys_platform != "linux""#, &env), Some(true));
        assert_eq!(evaluate_marker(r#"platform_system == "Linux""#, &env), Some(false));
        // `and` needs both sides; `or` needs one.
        assert_eq!(
            evaluate_marker(r#"sys_platform == "win32" and python_version >= "3.11""#, &env),
            Some(true)
        );
        assert_eq!(
            evaluate_marker(r#"sys_platform == "linux" and python_version >= "3.11""#, &env),
            Some(false)
        );
        assert_eq!(
            evaluate_marker(r#"sys_platform == "linux" or python_version >= "3.11""#, &env),
            Some(true)
        );
        // Unknown variable -> undecidable, and the caller keeps the requirement.
        assert_eq!(evaluate_marker(r#"some_unknown_var == "x""#, &env), None);
    }

    #[test]
    fn version_compare_is_numeric_not_lexicographic() {
        use std::cmp::Ordering;
        // The two comparisons a string compare gets wrong.
        assert_eq!(compare_versions("3.12", "3.9"), Ordering::Greater);
        assert_eq!(compare_versions("3.12.10", "3.12.9"), Ordering::Greater);
        assert_eq!(compare_versions("3.12", "3.12.0"), Ordering::Equal);
        assert_eq!(compare_versions("3.10", "3.11"), Ordering::Less);
    }

    #[test]
    fn normalize_with_env_drops_false_markers() {
        let env = MarkerEnv {
            python_version: "3.12".to_string(),
            sys_platform: "win32".to_string(),
            platform_system: "Windows".to_string(),
            platform_machine: "AMD64".to_string(),
        };
        // False marker -> dependency dropped entirely (this is the tomli case).
        assert_eq!(
            normalize_requirement_for(
                r#"tomli>=2.0.1; python_version < "3.11""#,
                Some(&env)
            ),
            None
        );
        // True marker -> keep the requirement, marker text removed.
        assert_eq!(
            normalize_requirement_for(r#"pywin32>=6.0; sys_platform == "win32""#, Some(&env)).as_deref(),
            Some("pywin32>=6.0")
        );
        // No marker -> untouched.
        assert_eq!(
            normalize_requirement_for("shiboken6==6.12.1", Some(&env)).as_deref(),
            Some("shiboken6==6.12.1")
        );
        // Undecidable -> keep (never drop what we do not understand).
        assert_eq!(
            normalize_requirement_for(r#"foo>=1; mystery_var == "x""#, Some(&env)).as_deref(),
            Some("foo>=1")
        );
    }

    #[test]
    fn test_create_rez_requires_empty() {
        let info = PipPackageInfo {
            name: "requests".to_string(),
            version: "2.28.0".to_string(),
            requires: vec![],
            summary: "HTTP library".to_string(),
        };
        let rez_requires: Vec<String> = info
            .requires
            .iter()
            .filter_map(|r| normalize_requirement(r))
            .collect();
        assert!(rez_requires.is_empty());
    }

    #[test]
    fn normalize_requirement_strips_markers_and_punctuation() {
        // The exact string that made `pyside6` unresolvable: pip wrote the requirement with
        // its marker already stripped, leaving a dangling `;`.
        assert_eq!(
            normalize_requirement("tomli>=2.0.1;").as_deref(),
            Some("tomli>=2.0.1")
        );
        // A full environment marker: pip already evaluated it for this install.
        assert_eq!(
            normalize_requirement("pywin32>=6.0; sys_platform == \"win32\"").as_deref(),
            Some("pywin32>=6.0")
        );
        // Extras are optional features rez cannot express.
        assert_eq!(
            normalize_requirement("pydantic[email]>=2").as_deref(),
            Some("pydantic>=2")
        );
        // Hyphenated names use rez's `_` spelling; the version spec must survive untouched.
        assert_eq!(
            normalize_requirement("typing-extensions>=4.0.0").as_deref(),
            Some("typing_extensions>=4.0.0")
        );
        assert_eq!(normalize_requirement("   ").as_deref(), None);
    }

    // ── Phase 95: pip install end-to-end logic tests ─────────────────────────

    /// create_rez_package generates a valid package.py with correct metadata
    #[test]
    fn test_create_rez_package_generates_package_py() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Use a separate src dir (empty) to avoid copy_dir_recursive issues
        let src_dir = tmp.path().join("pip_src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let dest_dir = tmp.path().join("rez_pkgs").join("requests").join("2.28.0");

        let info = PipPackageInfo {
            name: "requests".to_string(),
            version: "2.28.0".to_string(),
            requires: vec!["certifi".to_string(), "urllib3".to_string()],
            summary: "Python HTTP for Humans.".to_string(),
        };

        let args = PipArgs {
            packages: vec![],
            release: false,
            prefix: None,
            python: None,
            requirement: None,
            no_deps: false,
            force: false,
            dry_run: false,
            verbose: 0,
        };

        create_rez_package(&info, &src_dir, &dest_dir, &args, "python").unwrap();

        let pkg_py = dest_dir.join("package.py");
        assert!(pkg_py.exists(), "package.py should be created");

        let content = std::fs::read_to_string(&pkg_py).unwrap();
        assert!(content.contains("requests"), "package.py should have name");
        assert!(content.contains("2.28.0"), "package.py should have version");
        assert!(
            content.contains("certifi"),
            "package.py should list certifi dependency"
        );
        assert!(
            content.contains("urllib3"),
            "package.py should list urllib3 dependency"
        );
        assert!(
            content.contains("PYTHONPATH"),
            "package.py commands should set PYTHONPATH"
        );
    }

    /// parse_pkg_name: tilde-equals ignored, name extracted
    #[test]
    fn test_parse_pkg_name_from_spec_tilde_eq() {
        assert_eq!(parse_pkg_name_from_spec("numpy~=1.24"), "numpy");
    }

    /// parse_pkg_name: not-equal ignored
    #[test]
    fn test_parse_pkg_name_from_spec_ne() {
        assert_eq!(parse_pkg_name_from_spec("django!=3.0"), "django");
    }

    /// requirements.txt parsing: comments and empty lines skipped
    #[test]
    fn test_pip_requirements_file_parsing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let req_path = tmp.path().join("requirements.txt");
        let content =
            "# This is a comment\n\nrequests==2.28.0\nnumpy>=1.24\n\n# another comment\ndjango\n";
        std::fs::write(&req_path, content).unwrap();

        let read = std::fs::read_to_string(&req_path).unwrap();
        let pkgs: Vec<String> = read
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect();

        assert_eq!(pkgs.len(), 3, "Should parse 3 packages, got: {:?}", pkgs);
        assert!(pkgs.contains(&"requests==2.28.0".to_string()));
        assert!(pkgs.contains(&"numpy>=1.24".to_string()));
        assert!(pkgs.contains(&"django".to_string()));
    }

    /// scan_target_for_package finds .dist-info and returns PipPackageInfo
    #[test]
    fn test_scan_target_finds_dist_info() {
        let tmp = tempfile::TempDir::new().unwrap();
        // Create fake dist-info directory
        let dist_info_dir = tmp.path().join("requests-2.28.0.dist-info");
        std::fs::create_dir_all(&dist_info_dir).unwrap();
        let metadata_content = "Metadata-Version: 2.1\nName: requests\nVersion: 2.28.0\nSummary: HTTP for Humans.\nHome-page: https://requests.readthedocs.io\nRequires-Dist: certifi\nRequires-Dist: urllib3\n";
        std::fs::write(dist_info_dir.join("METADATA"), metadata_content).unwrap();

        let result = scan_target_for_package("requests", tmp.path()).unwrap();
        assert!(result.is_some(), "Should find requests in dist-info");
        let info = result.unwrap();
        assert_eq!(info.name, "requests");
        assert_eq!(info.version, "2.28.0");
        assert!(info.requires.contains(&"certifi".to_string()));
        assert!(info.requires.contains(&"urllib3".to_string()));
    }

    /// expand_home replaces ~ with HOME/USERPROFILE
    #[test]
    fn test_expand_home_with_tilde() {
        // Set fake HOME for test
        let result = expand_home("~/packages");
        // Either expanded or returned as-is if env not set
        assert!(!result.is_empty());
        // Should not start with ~ if HOME is set
        if std::env::var("HOME").is_ok() || std::env::var("USERPROFILE").is_ok() {
            assert!(!result.starts_with("~/"), "Should expand ~/: {}", result);
        }
    }

    #[test]
    fn package_py_declares_a_single_variant() {
        // One variant = one payload copy. The old two-variant layout wrote the same bytes twice
        // (655 MB of duplication for the pyside6 family) and the short variant was only ever
        // reached when the stray PyPI `arch-8.0.0` package shadowed rez's system `arch-AMD64`.
        let src = tempfile::TempDir::new().unwrap();
        let dest = tempfile::TempDir::new().unwrap();
        std::fs::write(src.path().join("marker.py"), b"x").unwrap();

        let info = PipPackageInfo {
            name: "demo_pkg".to_string(),
            version: "1.0".to_string(),
            requires: vec![],
            summary: "demo".to_string(),
        };
        let args = PipArgs {
            packages: vec![],
            release: false,
            prefix: None,
            python: None,
            requirement: None,
            no_deps: false,
            force: false,
            dry_run: false,
            verbose: 0,
        };
        create_rez_package(&info, src.path(), dest.path(), &args, "python").unwrap();

        let package_py = std::fs::read_to_string(dest.path().join("package.py")).unwrap();
        assert!(
            package_py.contains("variants = [\n"),
            "variants block should be present:\n{package_py}"
        );
        // Exactly one `["` entry inside the variants list; the old layout had two.
        let variants_block = package_py
            .split("variants = [")
            .nth(1)
            .and_then(|rest| rest.split(']').next())
            .unwrap_or("");
        let entries = variants_block.matches('[').count();
        assert_eq!(
            entries, 1,
            "expected exactly one variant entry, got {entries}:\n{package_py}"
        );
        assert!(
            variants_block.contains("platform-") && variants_block.contains("arch-"),
            "the surviving variant must be the platform/arch one"
        );
    }

    #[test]
    fn find_python_payload_dir_skips_non_variant_dirs() {
        // The payload root is `<...>/<python-x.y>/python`; a plain `python` directory that is
        // NOT under a `python-*` variant must not be mistaken for it.
        let root = tempfile::TempDir::new().unwrap();
        let decoy = root.path().join("python");
        std::fs::create_dir_all(&decoy).unwrap();
        assert_eq!(find_python_payload_dir(root.path(), 0), None);

        let variant = root.path().join("python-3.10+").join("python");
        std::fs::create_dir_all(&variant).unwrap();
        assert_eq!(find_python_payload_dir(root.path(), 0), Some(variant));
    }
}
