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

async function connectOne(server) {
  let transport;
  if (server.transport === "stdio") {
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
async function ensurePool(accountKey, servers) {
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
        entry.clients.set(server.id, await connectOne(server));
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
      const entry = await ensurePool(command.accountKey, servers);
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
      const entry = await ensurePool(command.accountKey, command.servers ?? []);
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
