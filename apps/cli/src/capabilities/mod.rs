//! The capability layer (D1): low-level "touches the system" tools the AI
//! assistant can call. Phase 1: file capabilities. Phase 2 adds network +
//! screen; Phase 4 adds computer operation.

pub mod file;
pub mod permissions;

use chatx_agent::tools::Tool;
use std::sync::Arc;

/// The standard tool set for the AI assistant, in presentation order.
///
/// `apps/chat` registers these into a [`chatx_agent::tools::ToolRegistry`]
/// at startup and applies the persisted policies ([`permissions::load_policies`]).
pub fn default_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(file::ReadFile::new()),
        Arc::new(file::ListDir::new()),
        Arc::new(file::SearchFiles::new()),
    ]
}
