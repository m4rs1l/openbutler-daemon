//! The backend that runs tool calls on this machine — today's spawn,
//! unchanged in behavior; the seam exists so another host can take the
//! same calls later.

use super::{ExecutionHost, ToolBackend};
use crate::tool_runtime::pipeline::{ToolCallContext, ToolDefinition, ToolFuture};

/// Runs every call locally, under the host's own permissions.
pub struct LocalBackend;

impl ToolBackend for LocalBackend {
    fn host(&self) -> ExecutionHost {
        ExecutionHost::Client
    }

    fn execute(&self, definition: &ToolDefinition, ctx: ToolCallContext) -> ToolFuture {
        // The tool clones what it needs into the box; the context can
        // drop here without borrowing the future.
        (definition.execute)(&ctx)
    }
}
