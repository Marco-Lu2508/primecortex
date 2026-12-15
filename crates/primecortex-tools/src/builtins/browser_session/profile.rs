//! Persistent profile naming and data-dir resolution.
use super::*;

/// Validate a persistent-profile NAME for `browser.open_profile`:
/// 1-64 chars of `[A-Za-z0-9_-]` only — no separators, dots or
/// traversal, so a name can never escape the profiles root.
pub(crate) fn validate_profile_name(name: &str) -> Result<String> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Err(PrimeCortexError::InvalidInput(format!(
            "browser.open_profile: profile name must be 1-64 chars of [A-Za-z0-9_-] \
             (a name, not a path), got {name:?}"
        )));
    }
    Ok(name.to_owned())
}

/// Map a validated profile name to `<data_dir>/browser-profiles/<name>`.
/// Confinement is structural (single validated component) and checked:
/// the result's parent must be exactly the profiles root.
pub(crate) fn resolve_profile_dir(data_dir: &std::path::Path, name: &str) -> Result<PathBuf> {
    let name = validate_profile_name(name)?;
    let base = data_dir.join("browser-profiles");
    let dir = base.join(&name);
    if dir.parent() != Some(base.as_path()) {
        return Err(PrimeCortexError::PermissionDenied(format!(
            "browser.open_profile: profile {name:?} escapes the browser-profiles directory"
        )));
    }
    Ok(dir)
}

/// Pure data-dir resolution for browser profiles (env values injected
/// for tests), mirroring the CLI chain: `$PRIMECORTEX_DATA_DIR`, then
/// `$XDG_DATA_HOME/primecortex`, then `<cwd>/primecortex-data`.
pub(crate) fn resolve_browser_data_dir(
    data_env: Option<std::ffi::OsString>,
    xdg_home: Option<std::ffi::OsString>,
    cwd: &std::path::Path,
) -> PathBuf {
    if let Some(dir) = data_env.filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(base) = xdg_home.filter(|v| !v.is_empty()) {
        return PathBuf::from(base).join("primecortex");
    }
    cwd.join("primecortex-data")
}

pub(crate) fn browser_profile_data_dir(ctx: &ToolContext) -> PathBuf {
    resolve_browser_data_dir(
        std::env::var_os("PRIMECORTEX_DATA_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        std::path::Path::new(&ctx.cwd),
    )
}
