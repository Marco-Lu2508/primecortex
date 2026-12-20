//! Lesson-related helpers split out of the agent loop.

pub mod discovered;
pub mod discovered_cmd;
pub mod discovered_contrast;
pub mod discovered_detect;
pub mod discovered_guard;
pub mod discovered_hops;
pub mod discovered_links;
pub mod discovered_links_html;
pub mod discovered_path;
pub mod discovered_persist;
pub mod discovered_plumbing;
pub mod discovered_shape;
pub mod discovered_structure;
pub mod discovered_write;
pub mod distill;
pub mod episodes;
pub mod episodes_attempt;
pub mod episodes_config;
pub mod episodes_render;
pub mod episodes_window;
pub mod fact_durability;
pub mod fact_merge;
pub mod feedback_config;
pub mod feedback_facts;
pub mod feedback_prefix;
pub mod feedback_reflect;
#[cfg(test)]
mod feedback_reflect_tests;
pub mod feedback_store;
pub mod followed;
#[cfg(test)]
mod followed_tests;
pub mod holdout;
pub mod inject;
#[cfg(test)]
mod invalid_tests;
pub mod selection;
pub mod signatures;
pub mod subtraj;
pub mod subtraj_write;
#[cfg(test)]
#[path = "t44_t46_tests.rs"]
mod t44_t46_tests;
pub mod verdict;
pub mod web_inject;
