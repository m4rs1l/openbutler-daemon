// Legacy SSE MCP fixture for tests not served by the stdio/http
// fixtures: GET opens the event stream and announces the endpoint,
// POSTs arrive on /messages/?sessionId=... and their JSON-RPC
// responses ride back over the stream.
import { createServer } from "node:http";

const port = Number(process.env.MCP_TEST_PORT || 0);
const sessions = new Map();

function sendEvent(res, event, data) {
  res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
}

const server = createServer(async (req, res) => {
  const url = new URL(req.url, "http://127.0.0.1");
  if (req.method === "GET" && url.pathname === "/sse") {
    const sessionId = `sess-${Date.now()}-${Math.random().toString(36).slice(2)}`;
    res.writeHead(200, {
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "keep-alive",
    });
    sessions.set(sessionId, res);
    res.write(`event: endpoint\ndata: /messages/?sessionId=${sessionId}\n\n`);
    req.on("close", () => sessions.delete(sessionId));
    return;
  }
  if (req.method === "POST" && url.pathname.startsWith("/messages")) {
    const sessionId = url.searchParams.get("sessionId");
    const stream = sessions.get(sessionId);
    let raw = "";
    for await (const chunk of req) raw += chunk;
    res.writeHead(202, { "content-type": "application/json" });
    res.end();
    let message;
    try {
      message = JSON.parse(raw);
    } catch {
      return;
    }
    if (message.id === undefined || message.id === null) return; // notification
    const reply = (result) => {
      if (stream) sendEvent(stream, "message", { jsonrpc: "2.0", id: message.id, result });
    };
    switch (message.method) {
      case "initialize":
        reply({
          protocolVersion: message.params?.protocolVersion ?? "2024-11-05",
          capabilities: { tools: {} },
          serverInfo: { name: "echo-sse-fixture", version: "0.0.1" },
        });
        break;
      case "ping":
        reply({});
        break;
      case "tools/list":
        reply({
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
        reply({ content: [{ type: "text", text: `echo:${message.params?.arguments?.text ?? ""}` }] });
        break;
      default:
        if (stream) {
          sendEvent(stream, "message", {
            jsonrpc: "2.0",
            id: message.id,
            error: { code: -32601, message: "method not found" },
          });
        }
    }
    return;
  }
  res.writeHead(404);
  res.end();
});
server.listen(port, "127.0.0.1", () => {
  console.log(`PORT=${server.address().port}`);
});
