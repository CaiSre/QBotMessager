//! QBotMessager 后端（Rust + Actix Web）。
//!

pub mod adapters;
pub mod api;
pub mod auth;
pub mod bootstrap;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod lifecycle;
pub mod markdown;
pub mod plugins;
pub mod renderer;
pub mod services;
pub mod state;
pub mod web;
pub mod worker;
