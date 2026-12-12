//! YAML workflows: multi-step runs the core executes on its own, so the main agent's
//! context only receives the final output.

pub mod def;
pub mod discover;
pub mod engine;
pub mod schema;
pub mod state;
pub mod template;
