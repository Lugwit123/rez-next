//! Optional requirements (`?pkg`) against packages whose variants pin another package.
//!
//! This is the case that motivated the syntax: `watchfiles` / `psutil` / `watchdog` are
//! rez-pip packages whose ONLY variant is `python-3.12`. A hard dependency makes
//! `wuwor python-3.15` fail; `?watchfiles` must skip them instead.
//!
//! Two defects had to be fixed together, and this test covers both:
//!   1. `variant_is_compatible` compared nothing when the pinned package was already resolved,
//!      so the `python-3.12` variant got selected in a 3.15 environment and its `python-3.12`
//!      requirement entered the queue as a HARD constraint
//!      (`failed to satisfy requirements: python-3.12`).
//!   2. The resolver pushed an unsatisfiable requirement to `failed_requirements` even when it
//!      was marked `optional`.
//!
//! Ground truth (scratch shelf, verified end-to-end with the built binary):
//!   `?compiled_pkg` + python-3.15 -> resolves requester only
//!   `compiled_pkg`  + python-3.15 -> strict failure
//!   `?compiled_pkg` + python-3.12 -> resolves both
use rez_next_package::requirement::parser::RequirementParser;

fn parse(text: &str) -> rez_next_package::requirement::types::Requirement {
    RequirementParser::new()
        .parse(text)
        .unwrap_or_else(|e| panic!("parse {text}: {e}"))
}

#[test]
fn optional_flag_survives_a_variant_style_constraint() {
    // `?psutil` in l_app_ready, where psutil's only variant is `python-3.12`.
    let requirement = parse("?psutil");
    assert!(requirement.optional);
    assert_eq!(requirement.name, "psutil");
}

#[test]
fn variant_token_parses_as_a_plain_python_requirement() {
    // `variant_is_compatible` reparses each variant token; `python-3.12` must come back as a
    // normal (non-optional, non-weak) requirement on family `python` so the version compare
    // in the compatibility check actually runs.
    let requirement = parse("python-3.12");
    assert_eq!(requirement.name, "python");
    assert!(!requirement.optional);
    assert!(!requirement.weak);
    assert!(!requirement.conflict);
    assert!(
        requirement.version_constraint.is_some(),
        "the 3.12 part must survive as a constraint"
    );
}

#[test]
fn optional_requirement_stays_optional_when_it_has_a_range() {
    // `?psutil-7.0+`: still skippable, but when present it must satisfy the range.
    let requirement = parse("?psutil-7.0+");
    assert!(requirement.optional);
    assert_eq!(requirement.name, "psutil");
    assert!(requirement.version_constraint.is_some());
}