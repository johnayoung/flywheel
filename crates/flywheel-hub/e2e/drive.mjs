import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const root = path.resolve(path.dirname(new URL(import.meta.url).pathname), "../../..");
const fw = process.env.FW || path.join(root, "target/debug/fw");
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "fw-hub-drive-e2e-"));
const out = process.argv[2] || path.join(tmp, "shots");
const dir = path.join(tmp, "drive");

const failures = [];
function check(ok, what) {
  console.log(`${ok ? "ok  " : "FAIL"} ${what}`);
  if (!ok) failures.push(what);
}

function drive(...args) {
  const r = spawnSync(fw, ["hub", "drive", ...args, "--dir", dir, "--json"], { encoding: "utf8", timeout: 180000 });
  let body = null;
  try {
    body = JSON.parse(r.stdout.trim().split("\n").pop());
  } catch {}
  return { code: r.status, body, stderr: r.stderr };
}

const alive = (pid) => {
  try {
    process.kill(pid, 0);
  } catch {
    return false;
  }
  try {
    const stat = fs.readFileSync(`/proc/${pid}/stat`, "utf8");
    return !/^[ZX]$/.test(stat.slice(stat.lastIndexOf(")") + 2).split(" ")[0]);
  } catch {
    return false;
  }
};

let pids = [];
try {
  const launched = drive("launch");
  check(launched.code === 0 && launched.body?.ok, `launch: ${launched.stderr.trim() || "ok"}`);
  pids = [launched.body?.hub_pid, launched.body?.browser_pid, launched.body?.emulator_pid].filter(Boolean);
  check(pids.length === 3 && pids.every(alive), `launch recorded live hub, browser, and viewport holder pids ${pids}`);
  check(launched.body?.hub_url?.startsWith("http://127.0.0.1:") && !launched.body.hub_url.endsWith(":7420"), `isolated hub on an ephemeral port: ${launched.body?.hub_url}`);
  check(launched.body?.state_dir === path.join(dir, "state"), "hub state lives in the drive dir");

  const again = drive("launch");
  check(again.code === 2 && /already runs/.test(again.stderr), "a second launch in the same dir is refused with exit 2");

  const doc = drive("doctor");
  check(doc.code === 0 && doc.body?.checks?.every((c) => c.ok), `doctor all ok: ${JSON.stringify(doc.body?.checks?.filter((c) => !c.ok))}`);

  const opened = drive("open", "/");
  check(opened.code === 0 && opened.body?.url === `${launched.body.hub_url}/`, `open / lands on the hub: ${opened.body?.url}`);

  const snap = drive("snapshot");
  check(snap.code === 0 && /tab "Specs/.test(snap.body?.snapshot || ""), "snapshot shows the Specs tab by accessible name");

  const ambiguous = drive("click", "--role", "button", "--name", "e");
  check(ambiguous.code === 1 && (ambiguous.body?.candidates?.length || 0) > 1, `ambiguous click lists candidates: ${ambiguous.body?.candidates?.slice(0, 3)}`);

  const clicked = drive("click", "--role", "tab", "--name", "Specs");
  check(clicked.code === 0 && /tab "Specs/.test(clicked.body?.clicked || ""), `click by accessible name: ${clicked.body?.clicked || clicked.stderr}`);
  const selected = drive("eval", "document.querySelector('[role=tab][aria-selected=true]')?.textContent || ''");
  check(selected.code === 0 && /Specs/.test(selected.body?.value || ""), `the click selected the Specs tab: ${JSON.stringify(selected.body?.value)}`);

  drive("click", "--role", "tab", "--name", "Sessions");
  const typed = drive("type", "drive-probe", "--name", "Filter sessions", "--role", "searchbox");
  const filter = drive("eval", "document.getElementById('list-filter').value");
  check(typed.code === 0 && filter.body?.value === "drive-probe", `type fills a field by accessible name: ${typed.stderr.trim() || filter.body?.value}`);
  drive("press", "Escape");

  drive("eval", `(() => { const s = document.createElement("select"); s.id = "drive-probe"; s.setAttribute("aria-label", "Drive probe"); for (const [v, t] of [["a", "Alpha"], ["b", "Bravo"]]) s.append(new Option(t, v)); document.body.prepend(s); return true; })()`);
  const picked = drive("select", "Bravo", "--name", "Drive probe", "--role", "combobox");
  const value = drive("eval", "document.getElementById('drive-probe').value");
  check(picked.code === 0 && picked.body?.selected === "Bravo" && value.body?.value === "b", `select picks an option by label: ${picked.stderr.trim() || value.body?.value}`);
  const missing = drive("select", "Charlie", "--name", "Drive probe", "--role", "combobox");
  check(missing.code === 1 && missing.body?.options?.join() === "Alpha,Bravo", `select of a missing option lists the offer: ${JSON.stringify(missing.body?.options)}`);
  drive("eval", "document.getElementById('drive-probe').remove()");

  const deskPath = path.join(out, "drive", "desktop.png");
  const desk = drive("screenshot", deskPath);
  check(desk.code === 0 && fs.existsSync(deskPath), `desktop screenshot written: ${desk.stderr.trim() || deskPath}`);

  const phone = drive("viewport", "phone");
  check(phone.code === 0 && phone.body?.width === 390 && phone.body?.touch > 0, `phone viewport: ${JSON.stringify(phone.body)}`);
  const tapped = drive("click", "--role", "tab", "--name", "Sessions");
  check(tapped.code === 0 && tapped.body?.tapped === true, `a click on the phone viewport is a touch tap: ${JSON.stringify(tapped.body)}`);
  const phonePath = path.join(out, "drive", "phone.png");
  const shot = drive("screenshot", phonePath);
  check(shot.code === 0 && fs.existsSync(phonePath), `phone screenshot written: ${shot.stderr.trim() || phonePath}`);
  const width = drive("eval", "innerWidth");
  check(width.body?.value === 390, `phone viewport persists across verbs: innerWidth ${width.body?.value}`);
  drive("eval", "(window.__flips = 0, matchMedia('(pointer: coarse)').addEventListener('change', () => window.__flips++), 1)");
  const coarse = drive("eval", "[matchMedia('(pointer: coarse)').matches, navigator.maxTouchPoints, window.__flips]");
  check(JSON.stringify(coarse.body?.value) === "[true,5,0]", `phone touch emulation holds between verbs (coarse, touch points, flips): ${JSON.stringify(coarse.body?.value)}`);

  const stopped = drive("stop");
  check(stopped.code === 0 && stopped.body?.stopped?.every((s) => s.state === "stopped"), `stop: ${JSON.stringify(stopped.body?.stopped)}`);
  check(pids.every((p) => !alive(p)), `no launched pid survives stop: ${pids.filter(alive)}`);
  check(fs.existsSync(deskPath) && fs.existsSync(phonePath), "screenshots survive stop");
  const after = drive("doctor");
  check(after.code === 2 && /no drive runs/.test(after.stderr), "verbs after stop say no drive runs (exit 2)");
} finally {
  for (const p of pids) {
    if (alive(p)) {
      try {
        process.kill(-p, "SIGKILL");
      } catch {}
      try {
        process.kill(p, "SIGKILL");
      } catch {}
    }
  }
}

if (failures.length) {
  console.log(`${failures.length} check(s) failed`);
  process.exit(1);
}
console.log("all drive checks passed");
