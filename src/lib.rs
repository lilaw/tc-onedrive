//! Total Commander 64-bit WFX plugin for OneDrive (`onedrive_fast.wfx64`).

pub mod auth;
pub mod config;
pub mod download;
pub mod graph;
pub mod settings_ui;
pub mod upload;
pub mod wfx;

pub use wfx::*;
