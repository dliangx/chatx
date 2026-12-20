//! `cli` — chatx's local-computer capability layer (decision D1 in
//! `docs/ai-assistant-capabilities.md`).
//!
//! This crate holds the low-level "touches the system" implementations the AI
//! assistant can call as tools: file reading, network requests, screen
//! capture, computer operation. The tool *framework* (the [`chatx_agent::tools`]
//! traits, registry, protocol, agent loop) lives in `chatx-agent`; this crate
//! implements those traits. `apps/chat` composes them.
//!
//! Keeping the capability implementations in one place gives the permission
//! model a single boundary to audit: everything that crosses into the local
//! computer goes through [`capabilities::permissions`].

pub mod capabilities;

pub use capabilities::default_tools;
