import fs from "node:fs";
import path from "node:path";

export const HUB_START_MS = 120000;

export async function hubListening(state, hub) {
  const deadline = Date.now() + HUB_START_MS;
  for (;;) {
    if (hub.exitCode !== null || hub.signalCode !== null) throw new Error(`hub exited (${hub.exitCode ?? hub.signalCode}) before it listened`);
    try {
      const info = JSON.parse(fs.readFileSync(path.join(state, "server.json"), "utf8"));
      const port = Number(String(info.listen).split(":").pop());
      if (port > 0) return { port, base: `http://127.0.0.1:${port}` };
    } catch {}
    if (Date.now() > deadline) throw new Error(`hub did not start within ${HUB_START_MS} ms`);
    await new Promise((r) => setTimeout(r, 100));
  }
}
