//! Scheduler slot leases + persisted heartbeat anchor (F5).
//!
//! `due_jobs_since` is a pure query: with two tickers over one data
//! dir both compute the same due set and both fire. The lease makes
//! firing exactly-once per `(job, slot)`: before a due job fires,
//! the ticker transactionally claims its slot in the schedule
//! store's `meta` table (`lease/{job}/{slot}` -> claimed-at). A
//! claim younger than the TTL blocks other tickers; an expired
//! claim (crashed claimer) may be re-claimed. Claims are written in
//! one DB transaction under the store file lock, so concurrent
//! tickers — threads or processes sharing the data dir — race on
//! the transaction, not on check-then-act memory state.
//!
//! The heartbeat anchor follows the same pattern: `heartbeat_last`
//! is persisted next to `previous_tick` so a restarted ticker
//! resumes the wake interval instead of firing immediately, and a
//! wake slot claimed by one ticker is not fired by another (the
//! loser adopts the persisted anchor).
//!
//! Leasing engages when `TickerConfig::previous_tick_store` is set
//! (the `schedule run` command always sets it). Without a store the
//! ticker keeps its legacy unclaimed behaviour.

use super::{FileJobStore, FiredHeartbeat, TickerConfig, fire_heartbeat_if_due};
use primecortex_orchestrate::schedule::registry::Job;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

/// How long a slot claim blocks other tickers. Long enough to span
/// a firing turn plus ticker overlap; an expired claim can be
/// re-claimed so a crashed claimer never loses a slot for good.
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(600);

/// Cap on slot enumeration when walking from the tick cursor to
/// `now` (pathological every-second cron after long downtime).
const MAX_SLOT_WALK: usize = 2_000_000;

impl FileJobStore {
    /// Persisted heartbeat anchor (`meta/heartbeat_last`, RFC3339),
    /// if any. Mirrors `previous_tick`.
    pub fn heartbeat_last(&self) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
        match self.db.get("meta", b"heartbeat_last") {
            Ok(Some(bytes)) => {
                let text: String = serde_json::from_slice(&bytes)?;
                let parsed = chrono::DateTime::parse_from_rfc3339(&text)
                    .map_err(|e| anyhow::anyhow!("heartbeat_last parse: {e}"))?;
                Ok(Some(parsed.with_timezone(&chrono::Utc)))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        }
    }

    /// Persist the heartbeat anchor in one transaction.
    pub fn set_heartbeat_last(&self, tick: chrono::DateTime<chrono::Utc>) -> anyhow::Result<()> {
        self.db
            .write(|tx| tx.put_json("meta", b"heartbeat_last", &tick.to_rfc3339()))
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    /// Transactionally claim `(job_id, slot)` at `claimed_at`.
    ///
    /// Returns `Ok(true)` when this caller won the claim (first
    /// claim, or the previous claim is older than `ttl`), `Ok(false)`
    /// when a live claim by another ticker blocks it. The read-check
    /// -write runs inside one store transaction, so two concurrent
    /// claims cannot both win.
    pub fn claim_slot(
        &self,
        job_id: &str,
        slot: &str,
        claimed_at: chrono::DateTime<chrono::Utc>,
        ttl: Duration,
    ) -> anyhow::Result<bool> {
        let key = format!("lease/{job_id}/{slot}");
        let ttl_chrono = chrono::Duration::from_std(ttl).unwrap_or_default();
        let won = self.db.write(|tx| {
            match tx.get("meta", key.as_bytes()) {
                Ok(Some(bytes)) => {
                    let text: String = serde_json::from_slice(&bytes).unwrap_or_default();
                    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(&text) {
                        let age = claimed_at.signed_duration_since(parsed.with_timezone(&chrono::Utc));
                        if age < ttl_chrono {
                            return Ok(false);
                        }
                    }
                    tx.put_json("meta", key.as_bytes(), &claimed_at.to_rfc3339())?;
                    Ok(true)
                }
                Ok(None) => {
                    tx.put_json("meta", key.as_bytes(), &claimed_at.to_rfc3339())?;
                    Ok(true)
                }
                Err(e) => Err(e),
            }
        });
        won.map_err(|e| anyhow::anyhow!("slot claim for {job_id}@{slot}: {e}"))
    }
}

/// The latest `k` cron slots of `job` in `(since, now]`, ascending,
/// as RFC3339 keys. Falls back to the cursor itself when no slot is
/// enumerable (due jobs always have one; the fallback keeps both
/// tickers keyed identically on the same cursor).
fn latest_slots(
    job: &Job,
    since: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    k: usize,
) -> Vec<String> {
    let keep = k.max(1);
    let mut ring: VecDeque<chrono::DateTime<chrono::Utc>> = VecDeque::with_capacity(keep);
    let mut cursor = since;
    let mut steps = 0usize;
    while steps < MAX_SLOT_WALK {
        steps += 1;
        match job.schedule.next_after(cursor, job.tz) {
            Ok(dt) => {
                let when = dt.with_timezone(&chrono::Utc);
                if when > now {
                    break;
                }
                if ring.len() == keep {
                    ring.pop_front();
                }
                ring.push_back(when);
                cursor = when;
            }
            Err(_) => break,
        }
    }
    if ring.is_empty() {
        vec![since.to_rfc3339()]
    } else {
        ring.iter().map(chrono::DateTime::to_rfc3339).collect()
    }
}

/// Filter `due` to the entries whose `(job, slot)` this ticker
/// claimed in the lease store. Duplicate entries for one job
/// (CatchUp bursts) claim distinct slots, oldest first. A claim
/// error fails the tick (the caller logs and retries next tick)
/// rather than risking a double fire. Without a lease store the
/// due set passes through unchanged (legacy behaviour).
pub(crate) fn claim_due_slots(
    cfg: &TickerConfig,
    due: Vec<Job>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Vec<Job>> {
    let Some(store) = &cfg.previous_tick_store else {
        return Ok(due);
    };
    let since = cfg
        .previous_tick
        .unwrap_or_else(|| now - chrono::Duration::from_std(cfg.interval).unwrap_or_default());
    let mut occurrences: HashMap<String, usize> = HashMap::new();
    for job in &due {
        *occurrences.entry(job.id.clone()).or_default() += 1;
    }
    let mut slots_by_job: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut claimed = Vec::with_capacity(due.len());
    for job in due {
        let occ = {
            let n = seen.entry(job.id.clone()).or_default();
            let cur = *n;
            *n += 1;
            cur
        };
        let slots = slots_by_job
            .entry(job.id.clone())
            .or_insert_with(|| latest_slots(&job, since, now, occurrences[&job.id]));
        let slot = slots
            .get(occ)
            .cloned()
            .unwrap_or_else(|| format!("{}#{occ}", since.to_rfc3339()));
        match store.claim_slot(&job.id, &slot, now, DEFAULT_LEASE_TTL)? {
            true => claimed.push(job),
            false => eprintln!(
                "schedule ticker: slot {}@{} already claimed by another ticker — skipping",
                job.id, slot
            ),
        }
    }
    Ok(claimed)
}

/// Fire the configured heartbeat when due, claiming the wake slot
/// first (when a lease store is attached) and persisting the anchor
/// after a fire. Returns `(fired, adopt_anchor)`: on a lost claim
/// the second element carries the persisted anchor for the caller
/// to adopt so both tickers converge on the same wake schedule.
pub(crate) async fn fire_heartbeat_claimed(
    cfg: &TickerConfig,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<(Option<FiredHeartbeat>, Option<chrono::DateTime<chrono::Utc>>)> {
    let Some(heartbeat) = &cfg.heartbeat else {
        return Ok((None, None));
    };
    if !heartbeat.is_due(cfg.heartbeat_last, now) {
        return Ok((None, None));
    }
    if let Some(store) = &cfg.previous_tick_store {
        let anchor = cfg
            .heartbeat_last
            .map(|t| {
                t + chrono::Duration::from_std(heartbeat.interval).unwrap_or_default()
            })
            .map_or_else(|| "first".to_owned(), |d| d.to_rfc3339());
        let won = store.claim_slot(
            &format!("heartbeat:{}", heartbeat.id),
            &anchor,
            now,
            DEFAULT_LEASE_TTL,
        )?;
        if !won {
            let adopt = store.heartbeat_last().ok().flatten();
            return Ok((None, adopt));
        }
    }
    let fired = fire_heartbeat_if_due(cfg, now).await?;
    if fired.is_some()
        && let Some(store) = &cfg.previous_tick_store
        && let Err(e) = store.set_heartbeat_last(now)
    {
        eprintln!("schedule ticker: heartbeat_last persist failed: {e}");
    }
    Ok((fired, None))
}

#[cfg(test)]
#[path = "schedule_lease_tests.rs"]
mod tests;
