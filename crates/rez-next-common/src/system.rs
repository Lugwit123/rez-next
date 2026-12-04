//! Cross-platform host identifiers using Rez-compatible spellings.

use serde::{Deserialize, Serialize};

/// Stable system identifiers used by implicit package requests and embedders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemInfo {
    pub platform: String,
    pub arch: String,
    pub os: String,
}

impl SystemInfo {
    /// Detect the current host using Rez's platform and architecture spelling.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            platform: detect_platform(),
            arch: detect_arch(),
            os: detect_os(),
        }
    }

    /// Requirements suitable for a system-dependent package variant.
    #[must_use]
    pub fn variant(&self) -> [String; 3] {
        [
            format!("platform-{}", self.platform),
            format!("arch-{}", self.arch),
            format!("os-{}", self.os),
        ]
    }

    /// Default weak requests appended to Rez resolves.
    #[must_use]
    pub fn implicit_packages(&self) -> [String; 3] {
        [
            format!("~platform=={}", self.platform),
            format!("~arch=={}", self.arch),
            format!("~os=={}", self.os),
        ]
    }
}

/// Return host variables required to start native Windows child processes.
///
/// These variables are deliberately supplied only when a caller builds an
/// explicit child environment. They are not part of a resolved Rez
/// environment and must not weaken environment isolation.
#[must_use]
#[cfg(target_os = "windows")]
pub fn windows_process_environment() -> Vec<(String, String)> {
    let host_environment: Vec<_> = std::env::vars().collect();
    ["SystemRoot", "WINDIR"]
        .into_iter()
        .filter_map(|required_name| {
            host_environment
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(required_name))
                .cloned()
        })
        .collect()
}

/// Return no host bootstrap variables on platforms without Windows process
/// startup requirements.
#[must_use]
#[cfg(not(target_os = "windows"))]
pub fn windows_process_environment() -> Vec<(String, String)> {
    Vec::new()
}

fn detect_platform() -> String {
    match std::env::consts::OS {
        "macos" => "osx".to_string(),
        other => other.to_string(),
    }
}

/// Architecture name, in the spelling `rez bind arch` uses on this platform.
///
/// `std::env::consts::ARCH` is the Rust triple spelling (`x86_64` on Windows x64), but rez
/// names the arch package with the OS spelling: Windows says `AMD64`, not `x86_64`. Returning
/// the Rust spelling made `implicit_packages` ask for `~arch==x86_64` while the bound package
/// is `arch-AMD64`, so nothing matched and EVERY `rez env` failed with
/// `failed to satisfy requirements: <first dependency>` (measured 2026-12-04).
#[cfg(target_os = "windows")]
fn detect_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "AMD64".to_string(),
        "x86" => "x86".to_string(),
        "aarch64" => "ARM64".to_string(),
        other => other.to_string(),
    }
}

#[cfg(target_os = "macos")]
fn detect_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64".to_string(),
        "aarch64" => "arm64".to_string(),
        other => other.to_string(),
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn detect_arch() -> String {
    match std::env::consts::ARCH {
        "aarch64" => "arm_64".to_string(),
        other => other.to_string(),
    }
}

#[cfg(target_os = "linux")]
fn detect_os() -> String {
    std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|content| {
            content.lines().find_map(|line| {
                line.strip_prefix("PRETTY_NAME=")
                    .map(|value| value.trim_matches('"'))
                    .filter(|value| !value.is_empty())
                    .map(make_safe_version_string)
            })
        })
        .unwrap_or_else(|| "linux".to_string())
}

/// Windows `os` version, matching what `rez bind os` writes.
///
/// Upstream returned the constant `"windows"`, which contradicts the package `rez bind os`
/// generates here (`os-10.0.26200.7462`). `implicit_packages` then asks for
/// `~os==windows`, no candidate matches, and EVERY `rez env` fails with
/// `failed to satisfy requirements: <first dependency>` - `--no-implicit` was the only way
/// to get an environment (measured 2026-12-04, this is a hard blocker).
///
/// Official rez (`platform_.py`) builds the version from `platform.win32_ver()`:
///
/// ```python
/// release, version, csd, ptype = platform.win32_ver()
/// toks = [item for item in (version, csd) if item]
/// return "windows-%s" % ".".join(toks)
/// ```
///
/// On Windows 10/11 `version` is the kernel version (`10.0.26200`) and `csd` is the build
/// (`7462`), so the result is `windows-10.0.26200.7462` - exactly the `rez bind os` version.
/// Reading it from the registry keeps the two in sync without a rebuild.
#[cfg(target_os = "windows")]
fn detect_os() -> String {
    // `CurrentBuildNumber` on its own (e.g. 26200) is not enough: the bound package uses the
    // full `10.0.<build>.<revision>` form, which is what `RtlGetVersion` reports and what
    // Python's `platform.win32_ver()` returns as `version` + `csd`.
    //
    // Values come back in two shapes and both are used below:
    //   CurrentBuildNumber    REG_SZ     26200
    //   UBR                   REG_DWORD  0x1d26      <- hexadecimal, must be converted
    fn reg_value(path: &str, name: &str) -> Option<String> {
        let output = std::process::Command::new("reg")
            .args(["query", path, "/v", name])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        // `    CurrentBuildNumber    REG_SZ    26200`
        // `    UBR                   REG_DWORD 0x1d26`
        let line = text
            .lines()
            .find(|line| line.trim_start().starts_with(name))?;
        let mut fields = line.split_whitespace();
        let _name = fields.next()?;
        let kind = fields.next()?;
        let raw = fields.next()?.trim();
        if kind.eq_ignore_ascii_case("REG_DWORD") {
            // `0x1d26` -> 7462
            let digits = raw.trim_start_matches("0x").trim_start_matches("0X");
            return u32::from_str_radix(digits, 16)
                .ok()
                .map(|value| value.to_string());
        }
        Some(raw.to_string())
    }

    const KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let major = reg_value(KEY, "CurrentMajorVersionNumber").unwrap_or_else(|| "10".to_string());
    let minor = reg_value(KEY, "CurrentMinorVersionNumber").unwrap_or_else(|| "0".to_string());
    let build = reg_value(KEY, "CurrentBuildNumber").unwrap_or_default();
    let revision = reg_value(KEY, "UBR").unwrap_or_default();

    if build.is_empty() {
        // No registry access: fall back to the bare name so `~os` simply does not match
        // rather than claiming a wrong version.
        return "windows".to_string();
    }
    let mut version = format!("{major}.{minor}.{build}");
    if !revision.is_empty() && revision != "0" {
        version.push('.');
        version.push_str(&revision);
    }
    // The VERSION is bare (`10.0.26200.7462`); `rez bind os` writes that, and
    // `~os==<value>` compares against it. The `windows-` prefix belongs to the PACKAGE NAME
    // (`platform` carries it as its version, `os` does not).
    version
}

#[cfg(target_os = "macos")]
fn detect_os() -> String {
    "osx".to_string()
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn detect_os() -> String {
    make_safe_version_string(std::env::consts::OS)
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn make_safe_version_string(value: &str) -> String {
    value
        .trim_matches(['.', '-'])
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detected_system_produces_three_rez_implicit_requests() {
        let system = SystemInfo::detect();
        let implicits = system.implicit_packages();

        assert_eq!(implicits[0], format!("~platform=={}", system.platform));
        assert_eq!(implicits[1], format!("~arch=={}", system.arch));
        assert_eq!(implicits[2], format!("~os=={}", system.os));
        assert!(implicits.iter().all(|request| !request.contains(' ')));
    }
}
