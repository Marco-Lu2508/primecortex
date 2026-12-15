//! Production holdout arm assignment (per-session, persisted by the store).

use super::super::*;

/// Default holdout split in percent: 0 (T9) — holdout is opt-in
/// via `PRIMECORTEX_HOLDOUT_PCT`; the default never puts real
/// sessions in the holdout arm. `primecortex learning report`
/// reads the accumulated arms when an operator enables a split.
pub const DEFAULT_HOLDOUT_PCT: u32 = 0;

/// Default holdout salt (fixed in code, documented here and in
/// `docs/LEARNING-SYSTEM.md`): changing it re-randomises every
/// arm, so it is an experiment-bookkeeping constant, not a per-run
/// knob. `PRIMECORTEX_HOLDOUT_SALT` overrides at factory time only.
pub const DEFAULT_HOLDOUT_SALT: &str = "primecortex-holdout-v1";

/// Parse a `PRIMECORTEX_HOLDOUT_PCT` value: digits only (trimmed),
/// 0..=100. Anything else is `None` (caller keeps its configured
/// pct — an invalid env never silently holds out everything or
/// nothing).
#[must_use]
pub fn parse_holdout_pct(value: Option<&str>) -> Option<u32> {
    let raw = value?.trim();
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok().filter(|p| *p <= 100)
}

/// Deterministic per-session holdout assignment (Opus Runde 6
/// Q4): `sha256("{salt}\\x1f{cwd}\\x1f{session_id}")[..8] mod 100
/// < pct` → `Holdout`, else `On`. Blocked by project: the cwd is
/// part of the preimage, so the same session id in two projects
/// draws independently, while one project's sessions split by
/// their own ids. Pure function of its inputs — same session,
/// same arm, across processes and restarts; the factory then
/// persists the outcome (`sessions.holdout_arm`) so a later salt
/// or pct change never moves a running experiment retroactively.
/// `pct` is clamped to ≤ 100 (0 = never holdout, 100 = always).
#[must_use]
pub fn assign_holdout_arm(
    session_id: &str,
    cwd: &str,
    pct: u32,
    salt: &str,
) -> crate::session_store::HoldoutArm {
    use crate::session_store::HoldoutArm;
    let pct = pct.min(100);
    if pct == 0 {
        return HoldoutArm::On;
    }
    if pct >= 100 {
        return HoldoutArm::Holdout;
    }
    let preimage = format!("{salt}\u{1f}{cwd}\u{1f}{session_id}");
    let digest = crate::guardrails::sha256_hex(preimage.as_bytes());
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&digest.as_bytes()[..8]);
    let value = u64::from_be_bytes(buf) % 100;
    if value < u64::from(pct) {
        HoldoutArm::Holdout
    } else {
        HoldoutArm::On
    }
}

/// Apply the factory holdout assignment to a config for one
/// session (Opus Runde 6 Q4): reads the split knobs from
/// `PRIMECORTEX_HOLDOUT_PCT` / `PRIMECORTEX_HOLDOUT_SALT` (falling
/// back to the config's own values), stores the effective knobs
/// back into `cfg` (so they enter the config hash), computes the
/// arm with [`assign_holdout_arm`], and — only when the mode is
/// still the default `ReadWrite` — flips a holdout draw to
/// [`LessonStoreMode::Holdout`]. An explicitly configured mode
/// (`off` / `readonly` / explicit `holdout` from
/// `PRIMECORTEX_LESSON_STORE`) always wins over the draw: the
/// assignment exists to measure production traffic, not to
/// override an operator's explicit arm. Env here only tunes the
/// split — it never selects an arm per process (that clusters
/// sessions and leaks the arm, Opus Q4).
///
/// Returns the drawn arm so the factory can persist it
/// (`SessionStore::set_holdout_arm`).
pub fn apply_holdout_assignment(
    cfg: &mut AgentConfig,
    session_id: &str,
    cwd: &str,
) -> crate::session_store::HoldoutArm {
    if let Some(pct) = parse_holdout_pct(std::env::var("PRIMECORTEX_HOLDOUT_PCT").ok().as_deref()) {
        cfg.holdout_pct = pct;
    }
    if let Ok(salt) = std::env::var("PRIMECORTEX_HOLDOUT_SALT")
        && !salt.trim().is_empty()
    {
        cfg.holdout_salt = salt;
    }
    let arm = assign_holdout_arm(session_id, cwd, cfg.holdout_pct, &cfg.holdout_salt);
    if arm == crate::session_store::HoldoutArm::Holdout
        && cfg.lesson_store_mode == LessonStoreMode::ReadWrite
    {
        cfg.lesson_store_mode = LessonStoreMode::Holdout;
    }
    arm
}
