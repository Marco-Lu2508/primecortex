//! Indexed lesson queries (LEARN-13): secondary-index extractors
//! and candidate fetchers for scope/error retrieval.
//!
//! The hot per-turn queries (`lessons_for_scope_opts`,
//! `lessons_for_error`, the fingerprint probe and the new-row
//! anti-junk check) used to decode the whole lessons table on
//! every call. They now fetch only bucket candidates from
//! secondary indexes and then apply the exact existing filters
//! (scope match, probation, quarantine, Jaccard tiers) to those
//! candidates — bucket assignment is a proved superset of each
//! query's matches, so results are unchanged while unrelated
//! rows are never decoded.
//!
//! Whole-store views (`all_lessons`, `count_lessons`,
//! `lesson_store_snapshot_hash`) stay full scans by definition:
//! their result *is* the whole store.
//!
//! Indexes (all rebuilt from values at open, no format change):
//! - `scope_exact`: the stored `scope_glob` (prefix superset;
//!   callers re-check equality).
//! - `scope_bucket`: one bucket per lesson (see
//!   [`extract_scope_bucket`]); queries fetch the buckets that
//!   can match (see [`scope_query_buckets`]).
//! - `error_exact`: normalized error signature.
//! - `error_token`: each normalized signature token (a near
//!   match with Jaccard ≥ 0.6 must share at least one token).

use std::collections::HashMap;

use primecortex_types::Result;

use crate::expel::normalize_error_string;
use crate::lessons::{Lesson, error_tokens, normalize_path};
use crate::store::MemoryStore;
use crate::store::api::{T_LESSONS, db_err};

/// Index name: stored scope glob.
pub(crate) const IDX_SCOPE_EXACT: &str = "scope_exact";
/// Index name: coarse scope bucket.
pub(crate) const IDX_SCOPE_BUCKET: &str = "scope_bucket";
/// Index name: normalized error signature.
pub(crate) const IDX_ERROR_EXACT: &str = "error_exact";
/// Index name: normalized error-signature tokens.
pub(crate) const IDX_ERROR_TOKEN: &str = "error_token";

fn decode_lesson(value: &[u8]) -> Option<Lesson> {
    serde_json::from_slice(value).ok()
}

/// `scope_exact` extractor: the stored scope glob as-is.
pub(crate) fn extract_scope_exact(value: &[u8]) -> Vec<Vec<u8>> {
    decode_lesson(value).map_or_else(Vec::new, |l| vec![l.scope_glob.into_bytes()])
}

/// One bucket key for a lesson (see module docs). Force lessons
/// live only in `force` (every query fetches it); structure
/// scopes only in `struct`; everything else by shape.
fn scope_bucket(lesson: &Lesson) -> Vec<u8> {
    if lesson.force {
        return b"force".to_vec();
    }
    if crate::subject::is_structure_scope(&lesson.scope_glob) {
        return b"struct".to_vec();
    }
    let p = normalize_path(&lesson.scope_glob);
    if p.is_empty() || p == "**" {
        b"all".to_vec()
    } else if !p.contains('/') {
        b"name".to_vec()
    } else if p.starts_with("**/") {
        b"deep".to_vec()
    } else {
        let first = p.split('/').next().unwrap_or("");
        if first.contains('*') || first.contains('?') {
            b"dirwild".to_vec()
        } else {
            format!("dir:{first}").into_bytes()
        }
    }
}

/// `scope_bucket` extractor.
pub(crate) fn extract_scope_bucket(value: &[u8]) -> Vec<Vec<u8>> {
    decode_lesson(value).map_or_else(Vec::new, |l| vec![scope_bucket(&l)])
}

fn normalized_signature(lesson: &Lesson) -> Option<String> {
    lesson
        .error_signature
        .as_deref()
        .map(normalize_error_string)
        .filter(|s| !s.is_empty())
}

/// `error_exact` extractor: normalized signature (already
/// normalized on write; re-normalized here so legacy migrated
/// rows index identically).
pub(crate) fn extract_error_exact(value: &[u8]) -> Vec<Vec<u8>> {
    decode_lesson(value).map_or_else(Vec::new, |l| {
        normalized_signature(&l).map_or_else(Vec::new, |s| vec![s.into_bytes()])
    })
}

/// `error_token` extractor: one key per signature token.
pub(crate) fn extract_error_token(value: &[u8]) -> Vec<Vec<u8>> {
    decode_lesson(value).map_or_else(Vec::new, |l| {
        normalized_signature(&l).map_or_else(Vec::new, |s| {
            error_tokens(&s)
                .into_iter()
                .map(String::into_bytes)
                .collect()
        })
    })
}

/// Buckets that can contain a lesson matching `path` under
/// [`crate::lessons::scope_matches`]: force/global/name/deep/
/// structure/wildcard-dir always, plus the literal first path
/// segment's directory bucket.
pub(crate) fn scope_query_buckets(path: &str) -> Vec<Vec<u8>> {
    let mut buckets: Vec<Vec<u8>> = [
        b"force".to_vec(),
        b"all".to_vec(),
        b"name".to_vec(),
        b"deep".to_vec(),
        b"struct".to_vec(),
        b"dirwild".to_vec(),
    ]
    .into_iter()
    .collect();
    let normalized = normalize_path(path);
    let first = normalized.split('/').next().unwrap_or("");
    if !first.is_empty() {
        buckets.push(format!("dir:{first}").into_bytes());
    }
    buckets
}

/// Fetch candidate lessons for `buckets` of the `scope_bucket`
/// index (deduplicated by id). `Ok(None)` = index unavailable on
/// this handle (caller falls back to the whole-store scan).
pub(crate) fn fetch_bucket_candidates(
    store: &MemoryStore,
    buckets: &[Vec<u8>],
) -> Result<Option<Vec<Lesson>>> {
    let fetched = store.db_handle().read(|r| {
        let mut acc: HashMap<String, Lesson> = HashMap::new();
        for bucket in buckets {
            match r.index_scan(T_LESSONS, IDX_SCOPE_BUCKET, bucket) {
                Ok(rows) => {
                    for (_, bytes) in rows {
                        let lesson: Lesson = serde_json::from_slice(&bytes).map_err(|e| {
                            primecortex_db::Error::Codec(format!("lesson decode: {e}"))
                        })?;
                        acc.entry(lesson.id.clone()).or_insert(lesson);
                    }
                }
                Err(
                    primecortex_db::Error::IndexNotFound(_)
                    | primecortex_db::Error::TableNotFound(_),
                ) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        Ok(Some(acc.into_values().collect()))
    });
    match fetched {
        Ok(v) => Ok(v),
        Err(primecortex_db::Error::Codec(m)) if m.starts_with("lesson decode:") => {
            Err(primecortex_types::PrimeCortexError::Storage(m))
        }
        Err(e) => Err(db_err(e)),
    }
}

/// Scope-query candidates for `path` (see [`scope_query_buckets`]).
pub(crate) fn fetch_scope_candidates(
    store: &MemoryStore,
    path: &str,
) -> Result<Option<Vec<Lesson>>> {
    fetch_bucket_candidates(store, &scope_query_buckets(path))
}

/// Fingerprint-probe candidates: structure-scoped lessons plus
/// force lessons (which match any probe).
pub(crate) fn fetch_fingerprint_candidates(store: &MemoryStore) -> Result<Option<Vec<Lesson>>> {
    fetch_bucket_candidates(store, &[b"force".to_vec(), b"struct".to_vec()])
}

/// Same-scope candidates for the anti-junk check: `scope_exact`
/// prefix scan (superset: scopes merely starting with the same
/// bytes included; the caller re-checks equality).
pub(crate) fn fetch_scope_exact_candidates(
    store: &MemoryStore,
    scope_glob: &str,
) -> Result<Option<Vec<Lesson>>> {
    let fetched = store
        .db_handle()
        .index_scan(T_LESSONS, IDX_SCOPE_EXACT, scope_glob.as_bytes());
    match fetched {
        Ok(rows) => {
            let mut out = Vec::with_capacity(rows.len());
            for (_, bytes) in rows {
                out.push(serde_json::from_slice::<Lesson>(&bytes).map_err(|e| {
                    primecortex_types::PrimeCortexError::Storage(format!("lesson decode: {e}"))
                })?);
            }
            Ok(Some(out))
        }
        Err(primecortex_db::Error::IndexNotFound(_) | primecortex_db::Error::TableNotFound(_)) => {
            Ok(None)
        }
        Err(e) => Err(db_err(e)),
    }
}

/// Error-query candidates for a normalized query signature:
/// exact-signature hits, token-sharing near candidates, and all
/// force lessons (which match any non-empty query), deduplicated
/// by id. The caller applies the tier rules.
pub(crate) fn fetch_error_candidates(
    store: &MemoryStore,
    normalized_query: &str,
) -> Result<Option<Vec<Lesson>>> {
    let mut seen: HashMap<String, Lesson> = HashMap::new();
    let mut scans: Vec<(&str, Vec<u8>)> =
        vec![(IDX_ERROR_EXACT, normalized_query.as_bytes().to_vec())];
    for token in error_tokens(normalized_query) {
        scans.push((IDX_ERROR_TOKEN, token.into_bytes()));
    }
    scans.push((IDX_SCOPE_BUCKET, b"force".to_vec()));
    for (index, prefix) in scans {
        match store.db_handle().index_scan(T_LESSONS, index, &prefix) {
            Ok(rows) => {
                for (_, bytes) in rows {
                    let lesson: Lesson = serde_json::from_slice(&bytes).map_err(|e| {
                        primecortex_types::PrimeCortexError::Storage(format!("lesson decode: {e}"))
                    })?;
                    seen.entry(lesson.id.clone()).or_insert(lesson);
                }
            }
            Err(
                primecortex_db::Error::IndexNotFound(_) | primecortex_db::Error::TableNotFound(_),
            ) => return Ok(None),
            Err(e) => return Err(db_err(e)),
        }
    }
    Ok(Some(seen.into_values().collect()))
}
