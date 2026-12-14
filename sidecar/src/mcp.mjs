// MCP connections: the pool is a cache, never correctness state.
//
// The sidecar stays a stateless model transport — a pool miss connects,
// a changed definition replaces the account's old entries, and process
// death drops everything (the next list reconnects). The daemon owns
// every decision: it resolves definitions (env/header values
// included), asks for discovery, and invokes tools only after its
// own gate. This module only connects, lists and calls.

import { createHash } from "node:crypto";

import { createMCPClient } from "@ai-sdk/mcp";
import { StdioMCPTransport } from "@ai-sdk/mcp/mcp-stdio";

const pool = new Map();

/// Live relay transports by session id: the daemon opens these on
/// the origin machine and forwards executor bytes here as
/// `host.data` commands; this side pushes message bytes back as
/// `host-data` events. One session, one transport — a replaced
/// pool entry closes its transports, which closes their sessions.
const relayTransports = new Map();

/// Feeds one executor stdout chunk into its transport's line
/// buffer, completing whole JSON-RPC messages to `onmessage`.
export function feedHostData(sessionId, dataBase64) {
  relayTransports.get(sessionId)?.feed(Buffer.from(dataBase64 ?? "", "base64"));
}

/// Ends one relay transport (its origin process is gone).
export function closeHostSession(sessionId) {
  relayTransports.get(sessionId)?.markClosed();
}

class RelayTransport {
  constructor(sessionId, emit) {
    this.sessionId = sessionId;
    this.emit = emit;
    this.buffer = "";
  }

  async start() {
    relayTransports.set(this.sessionId, this);
  }

  async send(message) {
    this.emit({
      type: "host-data",
      sessionId: this.sessionId,
      dataBase64: Buffer.from(JSON.stringify(message) + "\n").toString("base64"),
    });
  }

  async close() {
    relayTransports.delete(this.sessionId);
    this.emit({ type: "host-close", sessionId: this.sessionId });
  }

  feed(bytes) {
    this.buffer += bytes.toString("utf8");
    let newline;
    while ((newline = this.buffer.indexOf("\n")) >= 0) {
      const line = this.buffer.slice(0, newline);
      this.buffer = this.buffer.slice(newline + 1);
      if (!line.trim()) continue;
      try {
        this.onmessage?.(JSON.parse(line));
      } catch (error) {
        this.onerror?.(error instanceof Error ? error : new Error(String(error)));
      }
    }
  }

  markClosed() {
    relayTransports.delete(this.sessionId);
    this.onclose?.();
  }
}

/// Pending relay-session opens the daemon answers with
/// `host.opened` commands, keyed by request id.
const pendingOpens = new Map();
let openSeq = 0;

/// Resolves one pending session open (called from the command
/// dispatch when a `host.opened` command lands).
export function resolveHostOpened(command) {
  const pending = pendingOpens.get(command.requestId);
  if (!pending) return;
  pendingOpens.delete(command.requestId);
  pending(command);
}

function bareServerId(id) {
  return id.startsWith("client:") ? id.slice("client:".length) : id;
}

/// Asks the daemon to open one relay session for an origin HTTP
/// server. The origin dials the address; this sidecar receives
/// only the session id and speaks HTTP over it.
async function openRelaySession(server, emit) {
  const requestId = `host-open-${++openSeq}`;
  const answer = new Promise((resolve) => pendingOpens.set(requestId, resolve));
  emit({
    type: "host-open-request",
    requestId,
    origin: server.relayOrigin,
    serverId: bareServerId(server.id),
    workspaceRoot: server.relayWorkspaceRoot,
    configHash: server.relayConfigHash,
  });
  const opened = await answer;
  if (!opened.sessionId) {
    throw new Error(opened.error ?? "the origin refused the session open");
  }
  return opened.sessionId;
}

/// One relayed byte connection: the executor dialed the target and
/// forwards its bytes here; this side writes raw bytes back. The
/// connection registers in the same map `feedHostData` routes by.
class RelayConn {
  constructor(sessionId, emit) {
    this.sessionId = sessionId;
    this.emit = emit;
    this.buffer = Buffer.alloc(0);
    this.closed = false;
    this.waiters = [];
  }

  async start() {
    relayTransports.set(this.sessionId, this);
  }

  feed(bytes) {
    this.buffer = Buffer.concat([this.buffer, bytes]);
    this.flush();
  }

  // Not `closed()`: the boolean property below shadows any method
  // of the same name, so a `closed()` call would throw "not a
  // function" into the command handler and kill the sidecar.
  markClosed() {
    this.closed = true;
    this.flush();
  }

  flush() {
    const waiters = this.waiters.splice(0);
    for (const wake of waiters) wake();
  }

  waitForData() {
    if (this.buffer.length > 0 || this.closed) return Promise.resolve();
    return new Promise((resolve) => this.waiters.push(resolve));
  }

  async close() {
    relayTransports.delete(this.sessionId);
    this.emit({ type: "host-close", sessionId: this.sessionId });
  }
}

/// Splits one complete HTTP response head (status line + headers)
/// from the buffer; null while the terminator has not arrived.
function splitHead(buffer) {
  const at = buffer.indexOf("\r\n\r\n");
  if (at < 0) return null;
  const headText = buffer.subarray(0, at).toString("latin1");
  const lines = headText.split("\r\n");
  const status = Number((lines[0] ?? "").split(" ")[1] ?? 0);
  const headers = new Map();
  for (const line of lines.slice(1)) {
    const colon = line.indexOf(":");
    if (colon > 0) {
      headers.set(line.slice(0, colon).trim().toLowerCase(), line.slice(colon + 1).trim());
    }
  }
  return { status, headers, rest: buffer.subarray(at + 4) };
}

/// Decodes a chunked body once its terminator has arrived.
function decodeChunked(buffer) {
  const parts = [];
  let at = 0;
  for (;;) {
    const lineEnd = buffer.indexOf("\r\n", at);
    if (lineEnd < 0) return null;
    const size = Number.parseInt(buffer.subarray(at, lineEnd).toString("latin1"), 16);
    if (Number.isNaN(size)) return null;
    const dataStart = lineEnd + 2;
    if (size === 0) {
      return buffer.length >= dataStart + 2 ? Buffer.concat(parts) : null;
    }
    if (buffer.length < dataStart + size + 2) return null;
    parts.push(buffer.subarray(dataStart, dataStart + size));
    at = dataStart + size + 2;
  }
}

/// Incremental SSE scanner: complete `data:` events out, leftover
/// text back. Comment lines and keep-alive blanks are dropped.
class SseScanner {
  constructor() {
    this.leftover = "";
  }

  push(text) {
    this.leftover += text;
    const messages = [];
    for (;;) {
      const boundary = /\r?\n\r?\n/.exec(this.leftover);
      if (!boundary) break;
      const block = this.leftover.slice(0, boundary.index);
      this.leftover = this.leftover.slice(boundary.index + boundary[0].length);
      const data = block
        .split(/\r?\n/)
        .filter((line) => line.startsWith("data:"))
        .map((line) => line.slice("data:".length).trim())
        .join("\n");
      if (!data) continue;
      try {
        messages.push(JSON.parse(data));
      } catch {
        // A non-JSON data block is not an MCP message; skip it.
      }
    }
    return messages;
  }
}

/// MCP Streamable HTTP over relay sessions: one relay connection
/// per HTTP request (the origin dials the server; its headers are
/// injected there and never reach this side), plus one long-lived
/// GET stream for server notifications. The transport interface
/// matches the relay transport's: the SDK client drives `send`
/// with JSON-RPC messages and receives every server message via
/// `onmessage`, whether it rode the POST response or the stream.
class HttpRelayTransport {
  constructor(server, emit) {
    this.server = server;
    this.emit = emit;
    this.url = new URL(server.relayUrl);
    this.protocolVersion = "2025-03-26";
    this.mcpSessionId = null;
    this.initialized = false;
    this.getStreamStarted = false;
  }

  async start() {}

  async close() {}

  async openConn() {
    const sessionId = await openRelaySession(this.server, this.emit);
    const conn = new RelayConn(sessionId, this.emit);
    await conn.start();
    return conn;
  }

  writeRaw(conn, bytes) {
    this.emit({
      type: "host-data",
      sessionId: conn.sessionId,
      dataBase64: Buffer.from(bytes).toString("base64"),
    });
  }

  requestHead(method, extraHeaders) {
    const lines = [
      `${method} ${this.url.pathname}${this.url.search} HTTP/1.1`,
      `Host: ${this.url.host}`,
      `Accept: application/json, text/event-stream`,
      `MCP-Protocol-Version: ${this.protocolVersion}`,
    ];
    if (this.mcpSessionId) lines.push(`Mcp-Session-Id: ${this.mcpSessionId}`);
    lines.push(...extraHeaders);
    return lines.join("\r\n") + "\r\n";
  }

  async readHead(conn) {
    for (;;) {
      const split = splitHead(conn.buffer);
      if (split) {
        conn.buffer = split.rest;
        return split;
      }
      if (conn.closed) throw new Error("the origin closed the connection before the response head");
      await conn.waitForData();
    }
  }

  async readBody(conn, head) {
    const type = head.headers.get("content-type") ?? "";
    if (type.includes("text/event-stream")) {
      return { stream: true, head };
    }
    const length = head.headers.get("content-length");
    if (length !== undefined) {
      const wanted = Number(length);
      while (conn.buffer.length < wanted && !conn.closed) await conn.waitForData();
      const body = conn.buffer.subarray(0, wanted);
      conn.buffer = conn.buffer.subarray(wanted);
      return { stream: false, body };
    }
    if ((head.headers.get("transfer-encoding") ?? "").includes("chunked")) {
      for (;;) {
        const decoded = decodeChunked(conn.buffer);
        if (decoded) return { stream: false, body: decoded };
        if (conn.closed) throw new Error("the origin closed the connection mid-chunk");
        await conn.waitForData();
      }
    }
    while (!conn.closed) await conn.waitForData();
    const body = conn.buffer;
    conn.buffer = Buffer.alloc(0);
    return { stream: false, body };
  }

  async post(message) {
    const conn = await this.openConn();
    try {
      const body = JSON.stringify(message);
      const head = this.requestHead("POST", [
        "Content-Type: application/json",
        `Content-Length: ${Buffer.byteLength(body)}`,
        "Connection: close",
      ]);
      this.writeRaw(conn, head + "\r\n" + body);
      const responseHead = await this.readHead(conn);
      this.captureSession(responseHead.headers);
      if (responseHead.status === 202) return [];
      const { stream, body: responseBody } = await this.readBody(conn, responseHead);
      if (responseHead.status >= 400) {
        throw new Error(
          `MCP HTTP ${responseHead.status}: ${responseBody ? responseBody.toString("utf8") : "request refused"}`,
        );
      }
      if (stream) {
        return await this.readStreamUntil(conn, message.id);
      }
      const text = responseBody.toString("utf8").trim();
      return text ? [JSON.parse(text)] : [];
    } finally {
      await conn.close();
    }
  }

  captureSession(headers) {
    const session = headers.get("mcp-session-id");
    if (session) this.mcpSessionId = session;
    const version = headers.get("mcp-protocol-version");
    if (version) this.protocolVersion = version;
  }

  async readStreamUntil(conn, wantedId) {
    const scanner = new SseScanner();
    const messages = [];
    let buffered = conn.buffer;
    conn.buffer = Buffer.alloc(0);
    for (;;) {
      for (const message of scanner.push(buffered.toString("utf8"))) {
        messages.push(message);
        if (wantedId !== undefined && message.id === wantedId) return messages;
      }
      buffered = Buffer.alloc(0);
      if (conn.closed) return messages;
      await conn.waitForData();
      buffered = conn.buffer;
      conn.buffer = Buffer.alloc(0);
    }
  }

  startGetStream() {
    if (this.getStreamStarted) return;
    this.getStreamStarted = true;
    void (async () => {
      let conn;
      try {
        conn = await this.openConn();
        const head = this.requestHead("GET", ["Connection: close"]);
        this.writeRaw(conn, head + "\r\n");
        await this.readHead(conn);
        const scanner = new SseScanner();
        let buffered = conn.buffer;
        conn.buffer = Buffer.alloc(0);
        for (;;) {
          for (const message of scanner.push(buffered.toString("utf8"))) {
            this.onmessage?.(message);
          }
          buffered = Buffer.alloc(0);
          if (conn.closed) return;
          await conn.waitForData();
          buffered = conn.buffer;
          conn.buffer = Buffer.alloc(0);
        }
      } catch (error) {
        this.onerror?.(error instanceof Error ? error : new Error(String(error)));
      } finally {
        await conn?.close();
      }
    })();
  }

  async send(message) {
    const messages = await this.post(message);
    for (const reply of messages) this.onmessage?.(reply);
    if (message.method === "initialize") this.initialized = true;
    if (message.method === "notifications/initialized") this.startGetStream();
  }
}

function messageOf(error) {
  return error?.message ? String(error.message) : String(error);
}

function errorEvent(requestId, message) {
  return { type: "error", id: requestId, kind: "other", retryable: false, message };
}

/// The environment a stdio server inherits before its own resolved
/// references: just enough for the process to start (PATH above all —
/// `npx` is found through it).
function baseEnv() {
  const env = {};
  for (const key of ["PATH", "HOME", "USERPROFILE", "SystemRoot", "TEMP", "TMP", "TMPDIR", "LANG", "LC_ALL"]) {
    if (process.env[key]) env[key] = process.env[key];
  }
  return env;
}

function keyFor(accountKey, servers) {
  const hash = createHash("sha256").update(JSON.stringify(servers)).digest("hex").slice(0, 32);
  return `${accountKey}:${hash}`;
}

async function connectOne(server, emit) {
  let transport;
  if (server.transport === "relay-http") {
    // The origin dials the server address itself; this transport
    // speaks Streamable HTTP over per-request relay sessions.
    return createMCPClient({ transport: new HttpRelayTransport(server, emit) });
  } else if (server.transport === "relay") {
    // The daemon already opened this session on the origin; the
    // transport only registers and relays bytes.
    transport = new RelayTransport(server.relaySessionId, emit);
  } else if (server.transport === "stdio") {
    transport = new StdioMCPTransport({
      command: server.command,
      args: server.args ?? [],
      env: { ...baseEnv(), ...(server.env ?? {}) },
      cwd: server.cwd,
      stderr: "inherit",
    });
  } else {
    transport = {
      type: server.transport,
      url: server.url,
      headers: server.headers ?? {},
    };
  }
  return createMCPClient({ transport });
}

/// The pool entry for one account configuration: connects what is
/// missing (in parallel), replaces whatever a previous configuration
/// for the same account left behind.
async function ensurePool(accountKey, servers, emit) {
  const list = servers ?? [];
  const key = keyFor(accountKey, list);
  const existing = pool.get(key);
  if (existing) {
    await existing.connecting;
    return existing;
  }
  for (const [oldKey, oldEntry] of [...pool.entries()]) {
    if (oldKey.startsWith(`${accountKey}:`)) {
      pool.delete(oldKey);
      for (const client of oldEntry.clients.values()) {
        try {
          await client.close();
        } catch {
          // Already gone; replacing is the point.
        }
      }
    }
  }
  const entry = {
    clients: new Map(),
    errors: new Map(),
    tools: new Map(),
    connecting: null,
  };
  entry.connecting = Promise.all(
    list.map(async (server) => {
      try {
        entry.clients.set(server.id, await connectOne(server, emit));
      } catch (error) {
        entry.errors.set(server.id, messageOf(error));
      }
    }),
  );
  pool.set(key, entry);
  await entry.connecting;
  return entry;
}

export async function handleMcp(command, emit) {
  try {
    if (command.type === "mcp.list") {
      const servers = command.servers ?? [];
      const entry = await ensurePool(command.accountKey, servers, emit);
      const listed = [];
      for (const server of servers) {
        const client = entry.clients.get(server.id);
        if (!client) {
          listed.push({ id: server.id, tools: [], error: entry.errors.get(server.id) ?? "server not connected" });
          continue;
        }
        try {
          if (!entry.tools.has(server.id)) {
            const definitions = await client.listTools();
            entry.tools.set(
              server.id,
              (definitions.tools ?? []).map((tool) => ({
                name: tool.name,
                ...(tool.description ? { description: tool.description } : {}),
                inputSchema: tool.inputSchema ?? { type: "object", properties: {} },
              })),
            );
          }
          listed.push({ id: server.id, tools: entry.tools.get(server.id) });
        } catch (error) {
          listed.push({ id: server.id, tools: [], error: messageOf(error) });
        }
      }
      emit({ type: "mcp-tools", requestId: command.requestId, servers: listed });
      return;
    }

    if (command.type === "mcp.call") {
      const entry = await ensurePool(command.accountKey, command.servers ?? [], emit);
      const client = entry.clients.get(command.serverId);
      if (!client) {
        emit(errorEvent(command.requestId, entry.errors.get(command.serverId) ?? "server not connected"));
        return;
      }
      const result = await client.callTool({
        name: command.tool,
        arguments: command.arguments ?? {},
        ...(command.timeoutMs ? { options: { timeout: command.timeoutMs } } : {}),
      });
      emit({ type: "mcp-result", requestId: command.requestId, result });
    }
  } catch (error) {
    emit(errorEvent(command.requestId, messageOf(error)));
  }
}
