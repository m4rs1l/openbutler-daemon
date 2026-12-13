// Minimal stdio MCP server fixture for the agent-loop tests: one
// `echo` tool. Speaks just enough JSON-RPC for initialize (and the
// SDK's server/discover probe, refused so the client falls back to
// the legacy handshake), tools/list and tools/call.
import { createInterface } from "node:readline";

function respond(id, result) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, result }) + "\n");
}

function fail(id, code, message) {
  process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, error: { code, message } }) + "\n");
}

const lines = createInterface({ input: process.stdin });
for await (const line of lines) {
  if (!line.trim()) continue;
  let message;
  try {
    message = JSON.parse(line);
  } catch {
    continue;
  }
  const { id, method, params } = message;
  if (id === undefined || id === null) continue; // notification
  switch (method) {
    case "server/discover":
      fail(id, -32601, "method not found");
      break;
    case "initialize":
      respond(id, {
        protocolVersion: params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "echo-fixture", version: "0.0.1" },
      });
      break;
    case "ping":
      respond(id, {});
      break;
    case "tools/list":
      respond(id, {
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
      });
      break;
    case "tools/call": {
      const text = params?.arguments?.text ?? "";
      respond(id, { content: [{ type: "text", text: `echo:${text}` }] });
      break;
    }
    default:
      fail(id, -32601, "method not found");
  }
}
