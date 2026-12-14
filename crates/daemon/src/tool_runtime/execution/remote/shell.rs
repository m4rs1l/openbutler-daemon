use super::scope::resolve_abs;
use super::*;

impl RemoteExecutorBackend {
    pub(super) async fn exec_shell(&self, ctx: &ToolCallContext) -> Value {
        let command = ctx
            .input
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let root = self.root_of(&ctx.workspace_root);
        let cwd = match ctx.input.get("cwd").and_then(Value::as_str) {
            Some(cwd) if !cwd.is_empty() => resolve_abs(&root, cwd),
            _ => root.clone(),
        };
        match self
            .run_cmd_sink(
                command,
                cwd,
                root,
                ctx.timeout_seconds,
                ctx.output_sink.as_deref(),
            )
            .await
        {
            Ok(collected) => {
                let status = match collected.state.as_str() {
                    "finished" if collected.exit_code == Some(0) => "completed",
                    "finished" | "failed" | "cancelled" => "failed",
                    "timed_out" => "timed_out",
                    _ => "failed",
                };
                json!({
                    "status": status,
                    "exitCode": collected.exit_code,
                    "error": collected.error,
                    "stdout": collected.stdout,
                    "stderr": collected.stderr,
                    "truncated": collected.truncated,
                })
            }
            Err(value) => value,
        }
    }
}
