//! Pure functional core for `sukima`.
//!
//! No IO, no unsafe code, no ambient clock or environment access. Every
//! external interaction enters as data and leaves as an explicit `Effect` or
//! pure plan value.
#![forbid(unsafe_code)]

pub mod ansi;
pub mod app;
pub mod config;
pub mod diff;
pub mod input;
pub mod kitty;
pub mod markdown;
pub mod model;
pub mod pane;
pub mod render;
pub mod secret;
pub mod target;
