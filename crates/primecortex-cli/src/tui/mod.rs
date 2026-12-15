//! `primecortex tui`: interactive terminal UI over the agent loop.
//!
//! Architecture: [`state`] is a pure reducer (key/turn events ->
//! transitions + effects) unit-tested headless; [`theme`] holds the
//! palette presets and exact rendered hitboxes; [`render`] + [`modals_render`]
//! draw the ratatui workspace; [`runtime`] executes effects (spawns turns,
//! parks approvals, persists providers/plugins/skills, loads sessions) and
//! feeds observer events back in.

pub mod commands;
pub mod markdown;
pub mod modals_render;
pub mod preview;
pub mod render;
pub mod runtime;
pub mod state;
pub mod syntax;
pub mod theme;

#[cfg(test)]
mod markdown_tests;
#[cfg(test)]
mod state_tests;
