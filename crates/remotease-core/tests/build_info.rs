//! M9 T1: build identity is stamped at compile time by remotease-core's
//! build script — the values `remotease version` and `GET /api/version`
//! report.

#[test]
fn build_info_consts_are_present_and_non_empty() {
    assert_eq!(
        remotease_core::build_info::VERSION,
        env!("CARGO_PKG_VERSION"),
        "REMOTEASE_VERSION must track the crate version"
    );
    // git_sha is a short hex in a checkout, "unknown" outside one
    // (release builds package from a clean tag).
    assert!(!remotease_core::build_info::GIT_SHA.is_empty());
    // build_date is a YYYY-MM-DD string or "unknown".
    assert!(!remotease_core::build_info::BUILD_DATE.is_empty());
}

#[test]
fn long_version_matches_the_display_format() {
    // `0.1.0 (abc1234, built 2026-10-05)` — what `remotease version`
    // and `remotease --version` print after the binary name.
    let long = remotease_core::build_info::LONG;
    assert!(long.starts_with(remotease_core::build_info::VERSION));
    assert!(long.contains(remotease_core::build_info::GIT_SHA));
    assert!(long.contains(remotease_core::build_info::BUILD_DATE));
    assert!(long.contains("built "));
}
