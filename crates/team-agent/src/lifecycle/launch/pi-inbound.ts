// Opt in with pi --mode rpc -e /path/to/pi-inbound.ts. No installation writes.
import { randomBytes } from "node:crypto";
import { chmodSync, lstatSync, mkdtempSync, realpathSync, rmdirSync, unlinkSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

export default function (pi: ExtensionAPI) {
  const dir = mkdtempSync(join(realpathSync(tmpdir()), "ta-"));
  const socket = join(dir, "pi");
  const key = randomBytes(32).toString("hex");
  writeFileSync(join(dir, "key"), key, { flag: "wx", mode: 0o600 });
  const pending = new Map<string, (disposition: string) => void>();
  let current: ExtensionContext | undefined;
  let inode: number | undefined;
  pi.on("message_start", ({ message }) => {
    if (message.role !== "user") return;
    const text = typeof message.content === "string" ? message.content :
      message.content.map(part => part.type === "text" ? part.text : "").join("");
    pending.get(text)?.("started");
  });
  const server = createServer(s => {
    s.setTimeout(5000, () => s.destroy());
    s.on("error", () => s.destroy());
    let data = "";
    s.setEncoding("utf8");
    s.on("data", part => {
      data += part;
      if (Buffer.byteLength(data) > 524288) return s.destroy();
      if (!data.includes("\n")) return;
      s.pause();
      try {
        const q = JSON.parse(data);
        const ctx = current;
        if (!ctx || q.v !== 1 || q.key !== key || q.pid !== process.pid || !q.rid ||
            q.cwd !== realpathSync(ctx.cwd) || lstatSync(socket).ino !== inode) return s.destroy();
        const session = ctx.sessionManager.getSessionId();
        if (!session || (q.session !== null && q.session !== session)) return s.destroy();
        const reply = (disposition: string) => {
          if (current !== ctx || ctx.sessionManager.getSessionId() !== session ||
              realpathSync(ctx.cwd) !== q.cwd) return s.destroy();
          s.end(JSON.stringify({v: 1, rid: q.rid, pid: process.pid, session, cwd: q.cwd, disposition}) + "\n");
        };
        if (q.op === "probe") return reply("observed");
        const text = q.body?.text;
        if (q.op !== "followUp" || !q.body?.ref || !q.body?.rid || q.session !== session ||
            typeof text !== "string" || !text.endsWith("[Team Agent inbox: " + q.body.ref + "]") ||
            pending.has(text)) return s.destroy();
        // The void return is not a receipt. Only the matching message_start
        // proves this turn began. A long-running busy turn stays uncertain.
        pending.set(text, disposition => {
          if (pending.delete(text)) reply(disposition);
        });
        s.once("close", () => pending.delete(text));
        pi.sendUserMessage(text, { deliverAs: "followUp" });
      } catch { s.destroy(); }
    });
  });
  server.maxConnections = 16;
  server.on("error", () => { delete process.env.TEAM_AGENT_PI_BRIDGE; });
  pi.on("session_start", async (_event, ctx) => {
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(socket, resolve);
    });
    server.unref();
    chmodSync(socket, 0o600);
    inode = lstatSync(socket).ino;
    current = ctx;
    process.env.TEAM_AGENT_PI_BRIDGE = socket;
  });
  pi.on("session_shutdown", async () => {
    current = undefined;
    pending.clear();
    delete process.env.TEAM_AGENT_PI_BRIDGE;
    server.close(() => {
      try { unlinkSync(join(dir, "key")); rmdirSync(dir); } catch { /* Never recursively delete a replaced path. */ }
    });
  });
}
