//! Skill lifecycle: extract candidates from runs, promote only on eval wins.
//!
//! A skill is a named procedure with instructions. Candidates are extracted
//! from successful sessions, scored by the eval crate, and promoted to
//! `Active` only when the measured win clears the threshold — that gate is
//! the core of PrimeCortex's learning advantage.

pub mod lifecycle;

pub use lifecycle::{PROMOTION_THRESHOLD, extract_candidate, promote_if_better};
