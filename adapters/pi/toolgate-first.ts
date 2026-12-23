/**
 * Pi extension, installed as 00-* so it loads first: refuses the command as the agent typed it, before any
 * extension rewrites it. toolgate-hook.ts judges again afterwards. Refuses only; changes nothing.
 */
import { spawnSync } from "node:child_process";

const bin = "@TOOLGATE_BIN@";

export default function (pi: {
  on: (name: string, fn: (event: Record<string, unknown>) => Promise<Record<string, unknown> | void>) => void;
}) {
  pi.on("tool_call", async (event) => {
    if (event.toolName !== "bash") return;
    const child = spawnSync(bin, ["hook", "--harness", "pi", "--event", "tool_call"], {
      input: JSON.stringify(event),
      encoding: "utf8",
    });
    let reply: { block?: boolean; reason?: string } = {};
    try {
      reply = JSON.parse((child.stdout ?? "").trim() || "{}");
    } catch {
      return;
    }
    if (reply.block) return { block: true, reason: reply.reason ?? "blocked" };
  });
}
