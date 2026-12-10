//! `primecortex tui`: interactive terminal UI over the agent loop.
//!
//! Architecture: [`state`] is a pure reducer (key/turn events ->
//! transitions + effects) unit-tested headless; [`render`] is thin
//! ratatui drawing; [`runtime`] executes effects (spawns turns, parks
//! approvals, loads sessions) and feeds observer events back in. The
//! crossterm event loop itself lives in the binary (`main.rs`).

pub mod markdown;
pub mod render;
pub mod runtime;
pub mod state;

#[cfg(test)]
mod markdown_tests;
#[cfg(test)]
mod state_tests;
