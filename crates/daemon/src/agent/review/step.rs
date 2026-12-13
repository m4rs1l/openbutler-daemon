//! `review_step`: one review per step — every call the prover cannot
//! vouch for is judged in a single request.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::tool_runtime::catalog::native_definition;
use crate::tool_runtime::pipeline::{GateDecision, GateReason, ToolCallContext, assess};

use super::super::kernel::binding::account_is_unrestricted;
use super::super::{CollectedCall, SessionState, TurnRequest, TurnRunner};

impl TurnRunner {
    /// One review per step: every call the prover cannot vouch for is judged in
    /// a single request, so the reviewer reads the step as one intent and the
    /// host pays for one decision instead of one per call.
    ///
    /// A single such call keeps the cheaper one-call prompt, and anything this
    /// pass cannot judge leaves `None` for the loop's per-call path.
    pub(crate) async fn review_step(
        &self,
        request: &TurnRequest,
        state: &SessionState,
        calls: &[CollectedCall],
        workspace: &Path,
    ) -> Vec<Option<crate::auto_review::reviewer::Answer>> {
        let mut answers: Vec<Option<crate::auto_review::reviewer::Answer>> =
            vec![None; calls.len()];
        let Some(host) = self.host.upgrade() else {
            return answers;
        };
        // Abort means abort: a stopped run asks nobody, so no review is spent.
        if self.stop.load(Ordering::SeqCst) {
            return answers;
        }
        let mut pending: Vec<(
            usize,
            crate::tool_runtime::pipeline::ToolDefinition,
            ToolCallContext,
            String,
        )> = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            let Some(definition) =
                native_definition(&call.name, workspace, request.command_shell.as_deref())
            else {
                continue;
            };
            let Ok((workspace_host, owner, origin, local_ok)) = self.workspace_binding() else {
                // Fail closed: a bound session whose record cannot be
                // read gets no auto-review probe on a guessed host.
                continue;
            };
            let Ok(context) = ToolCallContext::with_ask(
                call.arguments.clone(),
                request.approval_mode,
                workspace.to_path_buf(),
                workspace_host,
                crate::config::session_scratch_root(&owner, &self.session_id),
                self.data_root.clone(),
                self.session_id.clone(),
                request.command_shell.clone(),
                Some(Arc::new(self.ask_channel())),
            ) else {
                continue;
            };
            let context = context.with_stop(Some(Arc::clone(&self.stop)));
            let context = context
                .with_account(owner.clone())
                .with_sessions_unrestricted(account_is_unrestricted(&self.data_root, &owner))
                .with_origin(origin)
                .with_local_ok(local_ok);
            let GateDecision::NeedsApproval { gate_reason } = assess(&definition, &context) else {
                continue;
            };
            if gate_reason != GateReason::ManualReview {
                continue;
            }
            let fingerprint = crate::auto_review::approvals::fingerprint(
                &definition.name,
                &context.input,
                &context.workspace_root.display().to_string(),
            );
            // The loop lifts a waiting marker exactly once; a call carrying one
            // is not reviewed again here.
            if crate::auto_review::approvals::has_approval(
                &self.data_root,
                &fingerprint,
                &context.account_id,
            ) {
                continue;
            }
            if let Some(answer) = host.review_cache().get(&context.account_id, &fingerprint) {
                answers[index] = Some(answer);
                continue;
            }
            pending.push((index, definition, context, fingerprint));
        }
        if pending.is_empty() {
            return answers;
        }
        if pending.len() == 1 {
            // A one-element vector cannot fail here, and the crate forbids
            // expect: the shape carries the same guarantee.
            let popped = pending.pop();
            let (index, definition, context, fingerprint) = match popped {
                Some(item) => item,
                None => return answers,
            };
            answers[index] = self
                .review_action(request, state, &definition, &context, &fingerprint)
                .await;
            return answers;
        }
        // The stop may have landed while the contexts were built.
        if self.stop.load(Ordering::SeqCst) {
            return answers;
        }
        let step = self
            .review_step_call(request, state, &pending, "review")
            .await;
        if let Some(step) = step {
            for ((index, _, context, fingerprint), answer) in pending.iter().zip(step) {
                host.review_cache()
                    .put(&context.account_id, fingerprint, answer.clone());
                answers[*index] = Some(answer);
            }
        }
        answers
    }
}
