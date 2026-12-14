// Minimal Streamable HTTP MCP server fixture for the agent-loop
// tests: one `echo` tool over POST JSON-RPC (JSON responses, no SSE
// stream — the SDK client accepts either). Notifications are
// acknowledged with 202; GET (the optional server stream) is refused.
import { createServer } from "node:http";

const port = Number(process.env.MCP_TEST_PORT || 0);

function send(res, status, body, headers = {}) {
  const text = body === undefined ? "" : JSON.stringify(body);
  res.writeHead(status, { "content-type": "application/json", ...headers });
  res.end(text);
}

const server = createServer(async (req, res) => {
  if (req.method === "GET") {
    send(res, 405);
    return;
  }
  if (req.method !== "POST") {
    send(res, 405);
    return;
  }
  let raw = "";
  for await (const chunk of req) raw += chunk;
  let message;
  try {
    message = JSON.parse(raw);
  } catch {
    send(res, 400, { jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } });
    return;
  }
  const respond = (result) =>
    send(res, 200, { jsonrpc: "2.0", id: message.id, result }, { "mcp-session-id": "mcp-test-session" });
  switch (message.method) {
    case "initialize":
      respond({
        protocolVersion: message.params?.protocolVersion ?? "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: "echo-http-fixture", version: "0.0.1" },
      });
      break;
    case "ping":
      respond({});
      break;
    case "tools/list":
      respond({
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
    case "tools/call":
      respond({ content: [{ type: "text", text: `echo:${message.params?.arguments?.text ?? ""}` }] });
      break;
    default:
      if (message.id === undefined || message.id === null) {
        send(res, 202);
      } else {
        send(res, 200, {
          jsonrpc: "2.0",
          id: message.id,
          error: { code: -32601, message: "method not found" },
        });
      }
  }
});
server.listen(port, "127.0.0.1", () => {
  console.log(`PORT=${server.address().port}`);
});
