//! Optional requirements (`?pkg`): resolve and install when possible, skip when not.
//!
//! Why the syntax exists (2026-12-03): `watchfiles` is a compiled extension published only for
//! `python-3.12`. As a hard dependency it pins the whole environment to the 3.12 line
//! (`wuwor python-3.15` -> `failed to satisfy requirements: python-3.15, python-3.12`). The
//! existing `~` prefix is *weak*, which is the opposite direction: it never introduces the
//! package, so `~watchfiles` also drops it from working 3.12 environments.
//!
//! `?pkg` = "try to install it; if the solver cannot satisfy the spec, carry on without it".
use rez_next_package::requirement::parser::RequirementParser;

fn parse(text: &str) -> rez_next_package::requirement::types::Requirement {
    RequirementParser::new()
        .parse(text)
        .unwrap_or_else(|e| panic!("parse {text}: {e}"))
}

#[test]
fn plain_prefix_flags_are_false() {
    let req = parse("watchfiles");
    assert_eq!(req.name, "watchfiles");
    assert!(!req.weak, "plain requirement is not weak");
    assert!(!req.optional, "plain requirement is not optional");
    assert!(!req.conflict, "plain requirement is not a conflict");
}

#[test]
fn question_mark_marks_optional() {
    let req = parse("?watchfiles");
    assert_eq!(req.name, "watchfiles", "the prefix must not leak into the name");
    assert!(req.optional, "? sets optional");
    assert!(!req.weak, "? is not ~");
    assert!(!req.conflict, "? is not !");
}

#[test]
fn optional_keeps_the_version_constraint() {
    let req = parse("?watchfiles-1.2+");
    assert_eq!(req.name, "watchfiles");
    assert!(req.optional);
    assert!(
        req.version_constraint.is_some(),
        "?pkg-1.2+ must keep its range"
    );
}

#[test]
fn tilde_stays_weak_and_bang_stays_conflict() {
    // The three prefixes must stay distinct - they mean three different things.
    let weak = parse("~watchfiles");
    assert!(weak.weak && !weak.optional, "~ is weak only");

    let conflict = parse("!watchfiles");
    assert!(conflict.conflict && !conflict.optional, "! is conflict only");
}

#[test]
fn double_prefixes_are_not_special_cased() {
    // `!?pkg` / `~?pkg` have no defined meaning; the `?` must NOT be consumed as optional
    // there, or `!pkg` style conflict lists would silently change meaning.
    let bang = parse("!?watchfiles");
    assert!(bang.conflict, "! wins");
    assert!(!bang.optional, "? after ! is not optional");

    let tilde = parse("~?watchfiles");
    assert!(tilde.weak, "~ wins");
    assert!(!tilde.optional, "? after ~ is not optional");
}

#[test]
fn display_round_trips_the_prefix() {
    assert_eq!(parse("?watchfiles").to_string(), "?watchfiles");
    assert_eq!(parse("?watchfiles-1.2").to_string(), "?watchfiles-1.2");
    assert_eq!(parse("~watchfiles").to_string(), "~watchfiles");
    assert_eq!(parse("!watchfiles").to_string(), "!watchfiles");
}