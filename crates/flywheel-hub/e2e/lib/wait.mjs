export const WAIT_MS = 15000;

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export async function until(what, probe, ms = WAIT_MS, every = 100) {
  const end = Date.now() + ms;
  for (;;) {
    const got = await probe();
    if (got) return got;
    if (Date.now() > end) throw new Error(`timed out: ${what}`);
    await sleep(every);
  }
}
