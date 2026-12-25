//! Compile-time build metadata emitted by `build.rs`.

/// Crate package version from `Cargo.toml`.
pub fn app_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Short git commit SHA captured at build time, or `"unknown"` when git is unavailable.
pub fn git_commit() -> &'static str {
    option_env!("VCA_GIT_COMMIT").unwrap_or("unknown")
}

/// Cargo build profile (`"debug"` or `"release"`).
pub fn build_profile() -> &'static str {
    option_env!("VCA_BUILD_PROFILE").unwrap_or("unknown")
}

/// UTC build date (`YYYY-MM-DD`).
pub fn build_date() -> &'static str {
    option_env!("VCA_BUILD_DATE").unwrap_or("unknown")
}

/// Formatted human-readable build identifier, e.g. `"v0.1.0 (e56090b, release, 2026-12-26)"`.
pub fn build_identifier() -> String {
    format!(
        "v{} ({}, {}, {})",
        app_version(),
        git_commit(),
        build_profile(),
        build_date()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_identifier_contains_version_and_metadata() {
        let id = build_identifier();
        assert!(id.starts_with(&format!("v{}", app_version())));
        assert!(id.contains(git_commit()));
        assert!(id.contains(build_profile()));
        assert!(id.contains(build_date()));
    }
}
