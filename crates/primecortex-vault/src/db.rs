//! Pure-Rust embedded document database: content-addressed SHA-256 store,
//! append-only WAL (`wal.jsonl`), inverted BM25 full-text index, and
//! 1-hop Knowledge Graph — **zero SQLite, zero C dependencies**.

use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// One durable document stored in the pure-Rust vault database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultDoc {
    /// Logical key / relative Markdown path (e.g. `notes/infra/servers.md`, `MEMORY.md`).
    pub key: String,
    /// Document title.
    pub title: String,
    /// Category (`infra`, `memory`, `user`, `project`, `skill`, `runbook`).
    pub category: String,
    /// Markdown body.
    pub body: String,
    /// Freeform tags for filtering and graph edges.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Content SHA-256 hex digest.
    pub content_sha256: String,
    /// Last updated unix timestamp (seconds).
    pub updated_at: i64,
    /// Author / container instance ID that wrote this version.
    pub author: String,
}

/// Directed 1-hop Knowledge Graph edge (`from --[relation]--> to`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: String,
    pub relation: String,
    pub to: String,
}

/// Ranked BM25 search hit with optional 1-hop graph neighbors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub doc: VaultDoc,
    pub score: f64,
    pub related_edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum WalOp {
    PutDoc { doc: VaultDoc },
    DeleteDoc { key: String },
    AddEdge { edge: GraphEdge },
}

/// Pure-Rust embedded database combining content-addressed blobs, append-only WAL,
/// BM25 full-text search, and a 1-hop Knowledge Graph.
#[derive(Debug, Clone)]
pub struct RustVaultDb {
    root: PathBuf,
    docs: BTreeMap<String, VaultDoc>,
    edges: BTreeSet<GraphEdge>,
    /// Inverted index: lowercase token -> (doc_key -> term_frequency).
    inverted: HashMap<String, HashMap<String, usize>>,
    doc_lengths: HashMap<String, usize>,
}

impl RustVaultDb {
    /// Open (or initialize) a pure-Rust vault database under `root`.
    pub fn open(root: &Path) -> Result<Self> {
        let db_dir = root.join(".primecortex-db");
        fs::create_dir_all(db_dir.join("objects"))
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir vault db: {e}")))?;
        let mut db = Self {
            root: root.to_path_buf(),
            docs: BTreeMap::new(),
            edges: BTreeSet::new(),
            inverted: HashMap::new(),
            doc_lengths: HashMap::new(),
        };
        db.replay_wal()?;
        db.index_workspace_markdown()?;
        Ok(db)
    }

    fn db_dir(&self) -> PathBuf {
        self.root.join(".primecortex-db")
    }

    fn wal_path(&self) -> PathBuf {
        self.db_dir().join("wal.jsonl")
    }

    fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        let sha = sha256_hex(bytes);
        // SAFETY-UTF8: `sha` is lowercase hex (ASCII); byte 2 is a boundary.
        #[allow(clippy::string_slice)]
        let subdir = self.db_dir().join("objects").join(&sha[..2]);
        fs::create_dir_all(&subdir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir blob dir: {e}")))?;
        let path = subdir.join(&sha);
        // A truncated/corrupt existing blob must be repaired, not
        // kept forever because the path merely exists.
        if let Ok(existing) = fs::read(&path)
            && sha256_hex(&existing) == sha
        {
            return Ok(sha);
        }
        write_atomic(&path, bytes)?;
        Ok(sha)
    }

    fn append_wal(&self, op: &WalOp) -> Result<()> {
        let line = serde_json::to_string(op)
            .map_err(|e| PrimeCortexError::Storage(format!("serialize wal: {e}")))?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.wal_path())
            .map_err(|e| PrimeCortexError::Storage(format!("open wal: {e}")))?;
        writeln!(f, "{line}").map_err(|e| PrimeCortexError::Storage(format!("append wal: {e}")))?;
        f.sync_all()
            .map_err(|e| PrimeCortexError::Storage(format!("sync wal: {e}")))?;
        Ok(())
    }

    fn replay_wal(&mut self) -> Result<()> {
        let path = self.wal_path();
        if !path.is_file() {
            return Ok(());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| PrimeCortexError::Storage(format!("read wal: {e}")))?;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(op) = serde_json::from_str::<WalOp>(trimmed) {
                match op {
                    WalOp::PutDoc { doc } => {
                        self.docs.insert(doc.key.clone(), doc);
                    }
                    WalOp::DeleteDoc { key } => {
                        self.docs.remove(&key);
                    }
                    WalOp::AddEdge { edge } => {
                        self.edges.insert(edge);
                    }
                }
            }
        }
        self.rebuild_index();
        Ok(())
    }

    /// Scan human-readable Markdown files in `root` (`MEMORY.md`, `USER.md`, `notes/**`, `skills/**`)
    /// so files synced via Git from another container immediately enter the BM25 index.
    pub fn index_workspace_markdown(&mut self) -> Result<()> {
        let mut discovered = Vec::new();
        collect_markdown_files(&self.root, &self.root, &mut discovered, 0);
        for (rel, full) in discovered {
            let Ok(body) = fs::read_to_string(&full) else {
                continue;
            };
            let sha = sha256_hex(body.as_bytes());
            if self.docs.get(&rel).is_some_and(|d| d.content_sha256 == sha) {
                continue;
            }
            let title = extract_md_title(&body, &rel);
            let category = infer_category(&rel);
            let doc = VaultDoc {
                key: rel.clone(),
                title,
                category,
                body,
                tags: Vec::new(),
                content_sha256: sha,
                updated_at: now_unix(),
                author: "sync".to_owned(),
            };
            self.docs.insert(rel, doc);
        }
        self.rebuild_index();
        Ok(())
    }

    /// Insert or update a Markdown document: writes the readable `.md` file on disk,
    /// stores the content-addressed blob, appends the WAL record, and updates BM25.
    pub fn put_note(
        &mut self,
        key: &str,
        title: &str,
        category: &str,
        body: &str,
        tags: Vec<String>,
        author: &str,
    ) -> Result<VaultDoc> {
        let clean_key = sanitize_rel_key(key)?;
        // Front-door secret scan: the same pre-share check the exits
        // (team share, git sync) already apply.
        if let Some(reason) = crate::team_sync::scan_for_secrets(body)
            .or_else(|| crate::team_sync::scan_for_secrets(title))
        {
            return Err(PrimeCortexError::InvalidInput(format!(
                "blocked vault note: secret-like content detected ({reason}); \
                 remove credentials or use ${{ENV_VAR}} placeholders"
            )));
        }
        // Confined destination: refuse writes through symlinked
        // parents or a symlinked final component (checked before
        // and after parent creation).
        let full_path = crate::vcs::confined_dest(&self.root, &clean_key)?;
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| PrimeCortexError::Storage(format!("mkdir note parent: {e}")))?;
        }
        let full_path = crate::vcs::confined_dest(&self.root, &clean_key)?;
        let sha = self.write_blob(body.as_bytes())?;
        let doc = VaultDoc {
            key: clean_key.clone(),
            title: if title.trim().is_empty() {
                extract_md_title(body, &clean_key)
            } else {
                title.trim().to_owned()
            },
            category: category.trim().to_owned(),
            body: body.to_owned(),
            tags,
            content_sha256: sha,
            updated_at: now_unix(),
            author: author.to_owned(),
        };
        // WAL first (durable), then publish the visible file via a
        // hidden temp sibling + rename: a WAL failure leaves the
        // previous visible file untouched, and a crash before the
        // rename leaves only a dotfile temp the indexer skips.
        self.append_wal(&WalOp::PutDoc { doc: doc.clone() })?;
        let tmp = write_temp_sibling(&full_path, body.as_bytes())?;
        if let Err(e) = fs::rename(&tmp, &full_path) {
            let _ = fs::remove_file(&tmp);
            return Err(PrimeCortexError::Storage(format!(
                "publish note {}: {e}",
                clean_key
            )));
        }
        sync_parent_dir(&full_path);
        self.docs.insert(clean_key, doc.clone());
        self.rebuild_index();
        Ok(doc)
    }

    /// Add a 1-hop Knowledge Graph edge (e.g. `("node-01", "runs", "docker")`).
    pub fn add_edge(&mut self, from: &str, relation: &str, to: &str) -> Result<GraphEdge> {
        let edge = GraphEdge {
            from: from.trim().to_owned(),
            relation: relation.trim().to_owned(),
            to: to.trim().to_owned(),
        };
        if edge.from.is_empty() || edge.relation.is_empty() || edge.to.is_empty() {
            return Err(PrimeCortexError::InvalidInput(
                "graph edge requires non-empty from, relation, to".into(),
            ));
        }
        self.append_wal(&WalOp::AddEdge { edge: edge.clone() })?;
        self.edges.insert(edge.clone());
        Ok(edge)
    }

    /// Query 1-hop neighbors touching any token in `entity` (case-insensitive).
    #[must_use]
    pub fn neighbors(&self, entity: &str) -> Vec<GraphEdge> {
        let needle = entity.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        self.edges
            .iter()
            .filter(|e| {
                e.from.to_ascii_lowercase().contains(&needle)
                    || e.to.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect()
    }

    /// Pure-Rust BM25 full-text search across all vault documents + 1-hop graph context.
    #[must_use]
    pub fn search(
        &self,
        query: &str,
        category_filter: Option<&str>,
        limit: usize,
    ) -> Vec<SearchHit> {
        let terms = tokenize(query);
        let n = self.docs.len() as f64;
        if n == 0.0 {
            return Vec::new();
        }
        let avg_dl = (self.doc_lengths.values().sum::<usize>() as f64 / n).max(1.0);
        let k1 = 1.5;
        let b = 0.75;

        let mut scores: HashMap<&str, f64> = HashMap::new();
        if terms.is_empty() {
            for (k, d) in &self.docs {
                if category_filter.is_some_and(|c| !d.category.eq_ignore_ascii_case(c)) {
                    continue;
                }
                scores.insert(k.as_str(), 1.0);
            }
        } else {
            for term in &terms {
                let Some(postings) = self.inverted.get(term) else {
                    continue;
                };
                let df = postings.len() as f64;
                let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
                for (doc_key, &tf) in postings {
                    let Some(doc) = self.docs.get(doc_key) else {
                        continue;
                    };
                    if category_filter.is_some_and(|c| !doc.category.eq_ignore_ascii_case(c)) {
                        continue;
                    }
                    let dl = *self.doc_lengths.get(doc_key).unwrap_or(&1) as f64;
                    let tf_f = tf as f64;
                    let bm25 =
                        idf * ((tf_f * (k1 + 1.0)) / (tf_f + k1 * (1.0 - b + b * dl / avg_dl)));
                    *scores.entry(doc_key.as_str()).or_insert(0.0) += bm25;
                }
            }
        }

        let mut ranked: Vec<SearchHit> = scores
            .into_iter()
            .filter_map(|(k, score)| {
                let doc = self.docs.get(k)?.clone();
                let mut related = Vec::new();
                for t in &terms {
                    for edge in self.neighbors(t) {
                        if !related.contains(&edge) {
                            related.push(edge);
                        }
                    }
                }
                Some(SearchHit {
                    doc,
                    score,
                    related_edges: related,
                })
            })
            .collect();
        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.doc.key.cmp(&b.doc.key))
        });
        ranked.truncate(limit.max(1));
        ranked
    }

    /// Number of indexed documents.
    #[must_use]
    pub fn doc_count(&self) -> usize {
        self.docs.len()
    }

    /// Number of Knowledge Graph edges.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// List all stored document keys.
    #[must_use]
    pub fn list_keys(&self) -> Vec<String> {
        self.docs.keys().cloned().collect()
    }

    /// Compact prompt-ready digest of the most recent/important notes in the vault
    /// so every PrimeCortex instance starts with shared infrastructure & learned knowledge.
    #[must_use]
    pub fn prompt_digest(&self, max_docs: usize, max_chars: usize) -> String {
        if self.docs.is_empty() || max_docs == 0 || max_chars == 0 {
            return String::new();
        }
        let mut docs: Vec<&VaultDoc> = self.docs.values().collect();
        docs.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.key.cmp(&b.key)));
        let mut out = String::from("## Shared Knowledge Vault (Auto-Injected)\n");
        for d in docs.into_iter().take(max_docs) {
            // Never inject secret-bearing docs into prompts, even if
            // one arrived via an external sync.
            if crate::team_sync::scan_for_secrets(&d.body).is_some()
                || crate::team_sync::scan_for_secrets(&d.title).is_some()
            {
                continue;
            }
            let preview: String = d
                .body
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .take(3)
                .collect::<Vec<_>>()
                .join(" ");
            let clipped: String = preview.chars().take(220).collect();
            let line = format!("- [{}] {} ({}): {}\n", d.category, d.title, d.key, clipped);
            if out.len() + line.len() > max_chars {
                break;
            }
            out.push_str(&line);
        }
        out
    }

    /// Return all directed Knowledge Graph edges currently stored in the vault.
    #[must_use]
    pub fn all_edges(&self) -> Vec<GraphEdge> {
        self.edges.iter().cloned().collect()
    }

    /// Return a document by key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&VaultDoc> {
        self.docs.get(key)
    }

    fn rebuild_index(&mut self) {
        self.inverted.clear();
        self.doc_lengths.clear();
        for (key, doc) in &self.docs {
            let combined = format!(
                "{} {} {} {}",
                doc.key,
                doc.title,
                doc.tags.join(" "),
                doc.body
            );
            let tokens = tokenize(&combined);
            self.doc_lengths.insert(key.clone(), tokens.len().max(1));
            for tok in tokens {
                *self
                    .inverted
                    .entry(tok)
                    .or_default()
                    .entry(key.clone())
                    .or_insert(0) += 1;
            }
        }
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to a hidden temp sibling of `path`, fsynced, and
/// return the temp path. Callers rename it into place so a crash
/// never leaves a truncated file at the visible path.
pub(crate) fn write_temp_sibling(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| PrimeCortexError::Storage(format!("mkdir {}: {e}", parent.display())))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("vault-file");
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.tmp-{}-{seq}", std::process::id()));
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp)
        .map_err(|e| PrimeCortexError::Storage(format!("create {}: {e}", tmp.display())))?;
    if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(PrimeCortexError::Storage(format!(
            "write {}: {e}",
            tmp.display()
        )));
    }
    Ok(tmp)
}

/// Best-effort fsync of `path`'s parent directory so a rename is
/// durable (unsupported on some platforms; errors are ignored).
pub(crate) fn sync_parent_dir(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(dir) = fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }
}

/// Atomically replace `path` with `bytes`: temp sibling + fsync +
/// rename + parent-dir sync.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = write_temp_sibling(path, bytes)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(PrimeCortexError::Storage(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        )));
    }
    sync_parent_dir(path);
    Ok(())
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn sanitize_rel_key(key: &str) -> Result<String> {
    let clean = key.trim().trim_start_matches('/').replace('\\', "/");
    if clean.is_empty()
        || clean.contains("..")
        || clean.starts_with(".git")
        || clean.starts_with(".primecortex")
    {
        return Err(PrimeCortexError::InvalidInput(format!(
            "invalid vault key: {key:?}"
        )));
    }
    Ok(clean)
}

fn tokenize(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|s| s.len() >= 2)
        .map(ToOwned::to_owned)
        .collect()
}

fn extract_md_title(body: &str, fallback: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if let Some(h) = t.strip_prefix("# ") {
            let h = h.trim();
            if !h.is_empty() {
                return h.to_owned();
            }
        }
    }
    fallback.to_owned()
}

fn infer_category(rel: &str) -> String {
    if rel.eq_ignore_ascii_case("MEMORY.md") {
        "memory".into()
    } else if rel.eq_ignore_ascii_case("USER.md") {
        "user".into()
    } else if rel.starts_with("skills/") {
        "skill".into()
    } else if rel.starts_with("notes/infra/") {
        "infra".into()
    } else if rel.starts_with("notes/") {
        "note".into()
    } else {
        "doc".into()
    }
}

/// Collect Markdown files under `dir`, never following symlinks
/// (a symlinked dir could escape the vault or cycle forever) and
/// never descending past a fixed depth.
fn collect_markdown_files(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>, depth: usize) {
    const MAX_DEPTH: usize = 32;
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        // `DirEntry::file_type` does not follow symlinks.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if file_type.is_dir() {
            collect_markdown_files(base, &path, out, depth + 1);
        } else if file_type.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-db-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn ext6_index_does_not_follow_symlinked_dirs() {
        let root = test_root("ext6");
        let outside = test_root("ext6-out");
        fs::write(outside.join("secret.md"), "# Outside\nuniquetokenoutside\n").expect("w");
        fs::create_dir_all(root.join("notes")).expect("notes");
        fs::write(root.join("notes/ok.md"), "# Ok\nnormaltokenhere\n").expect("ok");
        std::os::unix::fs::symlink(&outside, root.join("notes/link")).expect("symlink");
        let db = RustVaultDb::open(&root).expect("open");
        assert!(
            db.search("uniquetokenoutside", None, 5).is_empty(),
            "files outside the vault root must not be indexed"
        );
        assert_eq!(db.search("normaltokenhere", None, 5).len(), 1);
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn ext6_index_survives_symlink_cycle() {
        let root = test_root("ext6loop");
        fs::create_dir_all(root.join("notes")).expect("notes");
        fs::write(root.join("notes/ok.md"), "# Ok\nlooptokenhere\n").expect("ok");
        std::os::unix::fs::symlink(&root, root.join("notes/loop")).expect("symlink");
        let db = RustVaultDb::open(&root).expect("open must survive a symlink cycle");
        assert_eq!(db.search("looptokenhere", None, 5).len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ext8_truncated_blob_is_repaired_and_garbage_head_ignored() {
        let root = test_root("ext8");
        let mut db = RustVaultDb::open(&root).expect("open");
        let doc = db
            .put_note(
                "notes/a.md",
                "A",
                "note",
                "durable body content",
                vec![],
                "tester",
            )
            .expect("put");
        let blob_path_root = root.join(".primecortex-db/objects");
        // SAFETY-UTF8: `content_sha256` is lowercase hex (ASCII).
        #[allow(clippy::string_slice)]
        let blob_subdir = &doc.content_sha256[..2];
        let blob_path = blob_path_root.join(blob_subdir).join(&doc.content_sha256);
        fs::write(&blob_path, b"x").expect("truncate blob");
        db.put_note(
            "notes/a.md",
            "A",
            "note",
            "durable body content",
            vec![],
            "tester",
        )
        .expect("re-put");
        assert_eq!(
            fs::read(&blob_path).expect("read blob"),
            b"durable body content",
            "a truncated blob must be repaired, not kept because it exists"
        );
        let vcs = crate::VaultVcs::open(&root).expect("vcs");
        fs::write(root.join(".primecortex-vcs/HEAD"), "not-a-sha\n").expect("garbage head");
        assert_eq!(vcs.head(), None, "garbage HEAD must be ignored");
        let commit = vcs.commit("tester", "after garbage head").expect("commit");
        assert_eq!(commit.parent, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ext27_put_note_refuses_symlink_escapes() {
        let root = test_root("ext27");
        let outside = test_root("ext27-out");
        fs::create_dir_all(root.join("notes")).expect("notes");
        std::os::unix::fs::symlink(&outside, root.join("notes/shared")).expect("dir symlink");
        let mut db = RustVaultDb::open(&root).expect("open");
        let err = db
            .put_note(
                "notes/shared/evil.md",
                "Evil",
                "note",
                "evil body",
                vec![],
                "tester",
            )
            .expect_err("write through symlinked dir must be refused");
        assert!(
            err.to_string().contains("symlink") || err.to_string().contains("escapes"),
            "{err}"
        );
        assert!(
            !outside.join("evil.md").exists(),
            "nothing may be written outside"
        );
        // Symlinked final component.
        fs::write(outside.join("target.md"), "orig").expect("target");
        std::os::unix::fs::symlink(outside.join("target.md"), root.join("notes/linked.md"))
            .expect("file symlink");
        assert!(
            db.put_note("notes/linked.md", "L", "note", "evil2", vec![], "tester")
                .is_err(),
            "write through a symlinked file must be refused"
        );
        assert_eq!(
            fs::read_to_string(outside.join("target.md")).expect("t"),
            "orig"
        );
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn ext30_put_note_blocks_secrets_and_digest_excludes_them() {
        let root = test_root("ext30");
        let mut db = RustVaultDb::open(&root).expect("open");
        let body = format!("password = {}12345", "syntheticvalue");
        assert!(
            db.put_note("notes/leak.md", "Leak", "note", &body, vec![], "tester")
                .is_err(),
            "put_note must block secret-bearing bodies"
        );
        assert!(!root.join("notes/leak.md").exists());
        // A secret file arriving via sync (direct write + index) must
        // not leak into the prompt digest.
        fs::create_dir_all(root.join("notes")).expect("notes");
        fs::write(root.join("notes/leaked.md"), format!("# Leak\n{body}\n")).expect("write");
        db.index_workspace_markdown().expect("index");
        let digest = db.prompt_digest(10, 10_000);
        assert!(
            !digest.contains("syntheticvalue"),
            "prompt digest must exclude secret-bearing docs: {digest}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
