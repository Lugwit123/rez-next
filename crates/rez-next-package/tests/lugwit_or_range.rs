//! rez parity: OR-ranges (`a|b`) as pip emits them on converted packages.
//!
//! Ground truth is python rez: `VersionRange("1.25.4+<2.2.0|2.2.0.1+<3")` accepts
//! 2.8.0, and the requirement `urllib3-...` resolves to the family `urllib3`.
//! Before the fix the whole string was taken as the family name, so strict mode
//! reported `failed to satisfy requirements: urllib3-1.25.4+<2.2.0|2.2.0.1+<3`.
use rez_next_package::requirement::parser::RequirementParser;
use rez_next_version::Version;

fn satisfied(req_str: &str, family: &str, version: &str, expect: bool) {
    let req = RequirementParser::new()
        .parse(req_str)
        .unwrap_or_else(|e| panic!("parse {req_str}: {e}"));
    assert_eq!(req.name, family, "family of {req_str}");
    let v = Version::parse(version).unwrap();
    assert_eq!(
        req.is_satisfied_by(&v),
        expect,
        "{req_str} vs {version}"
    );
}

#[test]
fn pip_style_or_range_urllib3() {
    // botocore: 'urllib3-1.25.4+<2.2.0|2.2.0.1+<3'
    satisfied("urllib3-1.25.4+<2.2.0|2.2.0.1+<3", "urllib3", "2.8.0", true);
    satisfied("urllib3-1.25.4+<2.2.0|2.2.0.1+<3", "urllib3", "2.0.7", true);
    satisfied("urllib3-1.25.4+<2.2.0|2.2.0.1+<3", "urllib3", "1.0.0", false);
    satisfied("urllib3-1.25.4+<2.2.0|2.2.0.1+<3", "urllib3", "3.0.0", false);
}

#[test]
fn pip_style_or_range_rsa_and_ecdsa() {
    // python-jose: 'rsa-4.0+<4.1.1|4.1.1.1+<4.4|4.4.1+<5.0' and 'ecdsa<0.15|0.15.1+'
    satisfied(
        "rsa-4.0+<4.1.1|4.1.1.1+<4.4|4.4.1+<5.0",
        "rsa",
        "4.9.1",
        true,
    );
    satisfied(
        "rsa-4.0+<4.1.1|4.1.1.1+<4.4|4.4.1+<5.0",
        "rsa",
        "4.4",
        false,
    );
    satisfied("rsa-4.0+<4.1.1|4.1.1.1+<4.4|4.4.1+<5.0", "rsa", "4.0", true);
    satisfied("ecdsa<0.15|0.15.1+", "ecdsa", "0.19.2", true);
    satisfied("ecdsa<0.15|0.15.1+", "ecdsa", "0.14", true);
    satisfied("ecdsa<0.15|0.15.1+", "ecdsa", "0.15", false);
}

#[test]
fn pip_style_or_range_open_ended() {
    // statsmodels: 'pandas-1.4+<2.1.0|2.1.0.1+' and 'scipy-1.8+<1.9.2|1.9.2.1+'
    satisfied("pandas-1.4+<2.1.0|2.1.0.1+", "pandas", "2.3.0", true);
    satisfied("pandas-1.4+<2.1.0|2.1.0.1+", "pandas", "2.0.0", true);
    satisfied("pandas-1.4+<2.1.0|2.1.0.1+", "pandas", "1.0.0", false);
    satisfied("scipy-1.8+<1.9.2|1.9.2.1+", "scipy", "1.16.0", true);
    satisfied("scipy-1.8+<1.9.2|1.9.2.1+", "scipy", "1.9.2", false);
}

#[test]
fn plain_requirements_unchanged() {
    satisfied("urllib3-2.8.0+", "urllib3", "2.8.0", true);
    satisfied("urllib3-2.8.0+", "urllib3", "2.7.0", false);
    satisfied("python_jose", "python_jose", "3.5.0", true);
    satisfied("python-3.12", "python", "3.12.10", true);
}
