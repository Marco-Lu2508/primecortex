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
        let subdir = self.db_dir().join("objects").join(&sha[..2]);
        fs::create_dir_all(&subdir)
            .map_err(|e| PrimeCortexError::Storage(format!("mkdir blob dir: {e}")))?;
        let path = subdir.join(&sha);
        if !path.exists() {
            fs::write(&path, bytes)
                .map_err(|e| PrimeCortexError::Storage(format!("write blob: {e}")))?;
        }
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
        collect_markdown_files(&self.root, &self.root, &mut discovered);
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
        let full_path = self.root.join(&clean_key);
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| PrimeCortexError::Storage(format!("mkdir note parent: {e}")))?;
        }
        fs::write(&full_path, body)
            .map_err(|e| PrimeCortexError::Storage(format!("write note {}: {e}", clean_key)))?;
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
        self.append_wal(&WalOp::PutDoc { doc: doc.clone() })?;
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

fn collect_markdown_files(base: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_markdown_files(base, &path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Ok(rel) = path.strip_prefix(base)
        {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}
