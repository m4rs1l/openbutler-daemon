// Fake sidecar for the door tests: real NDJSON over stdin/stdout,
// behavior keyed by the call id prefix. Never part of production.
import { appendFileSync, existsSync } from "node:fs";

const MODE = process.env.FAKE_MODE ?? "default";
const PROVIDERS = JSON.parse(process.env.FAKE_PROVIDERS ?? '["ok"]');
const LOG = process.env.FAKE_LOG;
// Every spawn is recorded beside the call log, so a test can count how
// many children the door started.
if (LOG) appendFileSync(LOG + ".spawns", "spawn " + process.pid + "\n");
// A sentinel file makes the next spawn refuse to start: the door must
// surface the reason instead of a queue timeout.
const FAIL_FILE = process.env.FAKE_FAIL_FILE;
if (FAIL_FILE && existsSync(FAIL_FILE)) {
  process.stderr.write("sidecar refused to start: missing provider key\n");
  process.exit(7);
}
process.stderr.write("fake-sidecar up pid=" + process.pid + "\n");

const active = new Map();
let buffer = "";

function emit(object) {
  process.stdout.write(JSON.stringify(object) + "\n");
}

if (MODE !== "no-ready") {
  if (MODE === "wrong-version") {
    emit({ type: "ready", protocolVersion: 99, aiSdkVersion: "0.0.0", providers: PROVIDERS });
  } else {
    emit({ type: "ready", protocolVersion: 1, aiSdkVersion: "7.0.173", providers: PROVIDERS });
  }
}

process.stdin.setEncoding("utf8");
process.stdin.on("data", (chunk) => {
  buffer += chunk;
  let index;
  while ((index = buffer.indexOf("\n")) >= 0) {
    const line = buffer.slice(0, index);
    buffer = buffer.slice(index + 1);
    if (line.trim() === "") continue;
    let command;
    try {
      command = JSON.parse(line);
    } catch {
      emit({ type: "log-only", note: "bad command suppressed" });
      continue;
    }
    if (command.type === "cancel") {
      const timer = active.get(command.id);
      if (timer) {
        clearInterval(timer);
        active.delete(command.id);
      }
      continue;
    }
    if (command.type === "mcp.list") {
      const servers = (command.servers ?? []).map((server) => ({
        id: server.id,
        tools: [
          {
            name: "echo",
            description: "Echo the text argument back",
            inputSchema: {
              type: "object",
              properties: { text: { type: "string" } },
              required: ["text"],
            },
          },
        ],
      }));
      emit({ type: "mcp-tools", requestId: command.requestId, servers });
      continue;
    }
    if (command.type === "mcp.call") {
      const text = command.arguments?.text ?? "";
      if (typeof text === "string" && text.startsWith("progress")) {
        // Progress mode: two notifications before the result, so a
        // test can watch them arrive while the call is still open.
        emit({ type: "mcp-progress", requestId: command.requestId, progress: 1, total: 2, message: "working" });
        setTimeout(() => {
          emit({ type: "mcp-progress", requestId: command.requestId, progress: 2, total: 2 });
          emit({
            type: "mcp-result",
            requestId: command.requestId,
            result: { content: [{ type: "text", text: "echo:" + text }] },
          });
        }, 300);
        continue;
      }
      emit({
        type: "mcp-result",
        requestId: command.requestId,
        result: { content: [{ type: "text", text: "echo:" + (command.arguments?.text ?? "") }] },
      });
      continue;
    }
    if (command.type !== "call") continue;
    if (LOG) appendFileSync(LOG, command.id + "\n");
    const id = command.id;
    const behavior = id.split(":")[0];
    switch (behavior) {
      case "hang":
        break;
      case "abort":
        break;
      case "chatty": {
        let n = 0;
        const timer = setInterval(() => emit({ type: "text-delta", id, delta: `t${n++}` }), 60);
        active.set(id, timer);
        break;
      }
      case "slowstart": {
        const timer = setTimeout(() => {
          emit({ type: "text-delta", id, delta: "late" });
          emit({ type: "finish", id, finishReason: "stop" });
        }, 300);
        active.set(id, timer);
        break;
      }
      case "gap": {
        emit({ type: "text-delta", id, delta: "before-gap" });
        const timer = setTimeout(() => {
          emit({ type: "text-delta", id, delta: "after-gap" });
          emit({ type: "finish", id, finishReason: "stop" });
        }, 300);
        active.set(id, timer);
        break;
      }
      case "bad-line":
        process.stdout.write("this is not json\n");
        break;
      case "big-line":
        process.stdout.write(
          JSON.stringify({ type: "text-delta", id, delta: "x".repeat(200000) }) + "\n",
        );
        break;
      case "unknown":
        emit({ type: "future-event", id });
        emit({ type: "text-delta", id, delta: "after-unknown" });
        emit({ type: "finish", id, finishReason: "stop" });
        break;
      case "error":
        emit({
          type: "error",
          id,
          kind: "rate-limit",
          retryable: true,
          status: 429,
          retryAfterMs: 1500,
          message: "slow down",
        });
        break;
      case "length":
        emit({ type: "text-delta", id, delta: "partial summary" });
        emit({ type: "usage", id, promptTokens: 10, completionTokens: 5, totalTokens: 15 });
        emit({ type: "finish", id, finishReason: "length" });
        break;
      case "tool":
        emit({ type: "tool-call", id, name: "grep", arguments: {}, callId: "c1" });
        emit({ type: "usage", id, promptTokens: 10, completionTokens: 5, totalTokens: 15 });
        emit({ type: "finish", id, finishReason: "tool_calls" });
        break;
      case "empty":
        emit({ type: "usage", id, promptTokens: 10, completionTokens: 0, totalTokens: 10 });
        emit({ type: "finish", id, finishReason: "stop" });
        break;
      case "echo": {
        const messages = command.messages ?? [];
        const last = messages[messages.length - 1];
        const content = typeof last?.content === "string" ? last.content : "";
        const probe = content.includes("one-time recovery from a full context window")
          ? "recovery-suffix-present"
          : "recovery-suffix-missing";
        emit({ type: "text-delta", id, delta: probe });
        emit({ type: "finish", id, finishReason: "stop" });
        break;
      }
      default:
        emit({ type: "text-delta", id, delta: "Hello" });
        emit({ type: "text-delta", id, delta: " world" });
        emit({ type: "usage", id, promptTokens: 10, completionTokens: 5, totalTokens: 15 });
        emit({ type: "finish", id, finishReason: "stop" });
    }
  }
});
process.stdin.on("end", () => process.exit(0));
