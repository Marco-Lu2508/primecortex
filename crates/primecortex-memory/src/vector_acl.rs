//! Private exact cosine-similarity vector index with mandatory pre-retrieval ACL filtering (#27).
//!
//! Unauthorized documents are filtered *before* scoring/ranking so restricted
//! content can never leak via similarity or prompt injection.

use serde::{Deserialize, Serialize};

/// Access-control metadata attached to each indexed document chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkAcl {
    #[serde(default)]
    pub allowed_users: Vec<String>,
    #[serde(default)]
    pub allowed_departments: Vec<String>,
    #[serde(default)]
    pub public: bool,
}

impl ChunkAcl {
    #[must_use]
    pub fn permits(&self, user_id: &str, departments: &[String]) -> bool {
        if self.public {
            return true;
        }
        if self.allowed_users.iter().any(|u| u == user_id) {
            return true;
        }
        self.allowed_departments
            .iter()
            .any(|ad| departments.iter().any(|ud| ud.eq_ignore_ascii_case(ad)))
    }
}

/// One embedded document chunk in [`AclVectorIndex`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedChunk {
    pub id: String,
    pub text: String,
    pub embedding: Vec<f32>,
    pub acl: ChunkAcl,
}

/// One ranked search hit.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorHit {
    pub id: String,
    pub text: String,
    pub score: f32,
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut na = 0.0f32;
    let mut nb = 0.0f32;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        0.0
    } else {
        dot / denom
    }
}

/// In-memory ACL-enforced vector index (exact cosine search).
#[derive(Debug, Default, Clone)]
pub struct AclVectorIndex {
    chunks: Vec<IndexedChunk>,
}

impl AclVectorIndex {
    #[must_use]
    pub fn new() -> Self {
        Self { chunks: Vec::new() }
    }

    pub fn insert(&mut self, chunk: IndexedChunk) {
        self.chunks.retain(|c| c.id != chunk.id);
        self.chunks.push(chunk);
    }

    /// Filter strictly by `acl.permits(user_id, departments)` *before* ranking.
    #[must_use]
    pub fn search(
        &self,
        query: &[f32],
        user_id: &str,
        departments: &[String],
        top_k: usize,
    ) -> Vec<VectorHit> {
        let mut hits: Vec<VectorHit> = self
            .chunks
            .iter()
            .filter(|c| c.acl.permits(user_id, departments))
            .map(|c| VectorHit {
                id: c.id.clone(),
                text: c.text.clone(),
                score: cosine(query, &c.embedding),
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(top_k);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_acls_before_ranking() {
        let mut idx = AclVectorIndex::new();
        idx.insert(IndexedChunk {
            id: "secret-fin".into(),
            text: "payroll".into(),
            embedding: vec![1.0, 0.0],
            acl: ChunkAcl {
                allowed_users: Vec::new(),
                allowed_departments: vec!["finance".into()],
                public: false,
            },
        });
        idx.insert(IndexedChunk {
            id: "pub-doc".into(),
            text: "handbook".into(),
            embedding: vec![0.8, 0.2],
            acl: ChunkAcl {
                allowed_users: Vec::new(),
                allowed_departments: Vec::new(),
                public: true,
            },
        });

        let eng = idx.search(&[1.0, 0.0], "alice", &["engineering".into()], 5);
        assert_eq!(eng.len(), 1);
        assert_eq!(eng[0].id, "pub-doc");

        let fin = idx.search(&[1.0, 0.0], "bob", &["finance".into()], 5);
        assert_eq!(fin.len(), 2);
        assert_eq!(fin[0].id, "secret-fin");
    }
}
