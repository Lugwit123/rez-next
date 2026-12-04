use rez_next_version::{Version, VersionRange};

#[test]
fn probe_pydantic_core_range() {
    let lower = Version::parse("2.46.5").unwrap();
    let upper = Version::parse("2.46.5.1").unwrap();
    assert!(lower < upper, "2.46.5 must be < 2.46.5.1");

    let r = VersionRange::parse(">=2.46.5,<2.46.5.1").unwrap();
    assert!(r.contains(&lower), "range must accept 2.46.5");
    assert!(!r.contains(&upper), "range must reject 2.46.5.1");
}
