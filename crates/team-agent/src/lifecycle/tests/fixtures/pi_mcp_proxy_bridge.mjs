// A loaded public MCP registration bridge, exported the way another Pi extension
// exposes it. It records every server name it is asked to register.
export function registerMcpServer({ name, definition }) {
  const log = (globalThis.__teamAgentProxyBridge ??= { registrations: [], disposals: [] });
  log.registrations.push({ name, tools: definition?.includeTools ?? null });
  return { dispose() { log.disposals.push(name); } };
}
