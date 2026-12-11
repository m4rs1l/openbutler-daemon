//! The frozen prompt texts and the roles that carry them — byte-identical
//! to the legacy TypeScript.
//!
//! Source of record: `src/agent-instructions.ts`, `src/tools/timeout.ts`
//! and `src/memory-document.ts` in the legacy tree, extracted mechanically
//! (a template-literal scanner, never hand transcription) on 2026-11-17:
//! every `${...}` slot was resolved from the same source constants before
//! the bytes landed here. The frozen assembly (`buildAgentSystem`, in
//! `assembly.rs`) wraps these texts with live context; these are the texts
//! it must never alter.

mod assembly;
mod roles;

pub use assembly::{SystemPromptContext, build_agent_system};
pub use roles::{
    AGENT_BASE, AGENT_INSTRUCTIONS, AgentBase, BACKGROUND_INSTRUCTIONS, CUSTODIAN_BASE,
    CUSTODIAN_INSTRUCTIONS, MEMORY_DOCUMENT_GUIDANCE, PromptRole, TOOL_TIMEOUT_GUIDANCE,
    WORKER_BASE, WORKER_INSTRUCTIONS, background_policy,
};
