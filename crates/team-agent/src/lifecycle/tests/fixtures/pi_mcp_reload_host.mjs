// One Pi process driving generated Team seat extensions through Pi's lifecycle.
// Each listed wrapper is one extension load: session_start, a turn's
// before_agent_start, then session_shutdown. Listing the same wrapper twice is
// a /reload: the old load shuts down before a fresh module instance loads.
// mode: direct (native registerMcpServer + builtin MCP consumer), proxy (a
// loaded public registration bridge and Pi's `mcp` proxy tool), refuse (the
// native API rejects every registration).
import { writeFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";

const [mode, receiptPath, cwd, bridgePath, ...wrappers] = process.argv.slice(2);
if (!["direct", "proxy", "refuse"].includes(mode) || !receiptPath || !cwd || !bridgePath || wrappers.length === 0) {
  throw new Error("expected mode, receipt, cwd, bridge, and at least one wrapper");
}

const registry = new Map();
const attempts = [];
const unregistrations = [];
const loads = [];

function makePi() {
  const handlers = new Map();
  const pi = {
    on(event, handler) {
      const list = handlers.get(event) ?? [];
      list.push(handler);
      handlers.set(event, list);
    },
    getCommands() {
      return mode === "proxy"
        ? [{ name: "mcp-bridge", source: "extension", sourceInfo: { path: bridgePath, source: "local", scope: "user", origin: "top-level" } }]
        : [{ name: "mcp", source: "extension", sourceInfo: { path: "builtin:mcp", source: "builtin", scope: "user", origin: "top-level" } }];
    },
    getAllTools() {
      if (mode === "proxy") {
        return [{ name: "mcp", parameters: { type: "object", properties: { tool: { type: "string" }, args: { type: "object" } } } }];
      }
      return [...registry.entries()].flatMap(([name, config]) => Object.entries(config.toolExposure ?? {})
        .map(([tool, exposure]) => ({ name: `mcp__${name}__${tool}`, namespace: { name: `mcp__${name}` }, exposure })));
    },
    getActiveTools() {
      return this.getAllTools().filter((tool) => tool.exposure !== "hidden").map((tool) => tool.name);
    },
  };
  if (mode !== "proxy") {
    pi.registerMcpServer = (name, config) => {
      attempts.push(name);
      if (mode === "refuse") throw new Error("fixture host refuses this registration");
      registry.set(name, config);
    };
    pi.unregisterMcpServer = (name) => {
      unregistrations.push(name);
      registry.delete(name);
    };
  }
  return { pi, handlers };
}

function deadline(ms, label) {
  return new Promise((_resolve, reject) => setTimeout(() => reject(new Error(`${label} timed out`)), ms));
}

for (const [index, wrapper] of wrappers.entries()) {
  const extension = await import(`${pathToFileURL(wrapper).href}?load=${index}`);
  if (typeof extension.default !== "function") throw new Error("generated wrapper has no default extension factory");
  const { pi, handlers } = makePi();
  await extension.default(pi);
  const context = {
    cwd,
    aborted: false,
    shutDown: false,
    abort() { this.aborted = true; },
    shutdown() { this.shutDown = true; },
    sessionManager: { getSessionFile: () => undefined, getLeafId: () => undefined, getEntries: () => [] },
  };
  const firstAttempt = attempts.length;
  const record = { wrapper, error: null };
  try {
    for (const handler of handlers.get("session_start") ?? []) await handler({ type: "session_start" }, context);
  } catch (error) {
    record.error = String(error?.message ?? error);
  }
  record.attempts = attempts.slice(firstAttempt);
  if (record.error === null) {
    const beforeAgentStart = handlers.get("before_agent_start")?.[0];
    if (typeof beforeAgentStart !== "function") throw new Error("generated wrapper omitted before_agent_start wire binding");
    const binding = await Promise.race([beforeAgentStart({ systemPrompt: "BASE PROMPT" }, context), deadline(5_000, "wire binding")]);
    record.wirePrompt = binding?.systemPrompt ?? null;
    record.activeTools = pi.getActiveTools();
    record.registeredDuringLoad = [...registry.keys()];
  }
  for (const handler of handlers.get("session_shutdown") ?? []) await handler({ type: "session_shutdown" }, context);
  record.registeredAfterShutdown = [...registry.keys()];
  record.aborted = context.aborted;
  record.shutDown = context.shutDown;
  loads.push(record);
}

const bridge = globalThis.__teamAgentProxyBridge ?? { registrations: [], disposals: [] };
await writeFile(receiptPath, `${JSON.stringify({ mode, loads, unregistrations, bridge }, null, 2)}\n`, "utf8");
process.exit(0);
