import fs from "node:fs";

export const QUIET_BUSY_SHARE = 0.25;

function cpuTimes() {
  try {
    const fields = fs.readFileSync("/proc/stat", "utf8").split("\n")[0].trim().split(/\s+/).slice(1, 9).map(Number);
    const total = fields.reduce((a, b) => a + b, 0);
    return { total, idle: fields[3] + fields[4] };
  } catch {
    return null;
  }
}

export function window() {
  const start = cpuTimes();
  return () => {
    const end = cpuTimes();
    if (!start || !end || end.total <= start.total) return 0;
    return 1 - (end.idle - start.idle) / (end.total - start.total);
  };
}

export function timedChecks(check) {
  const slow = [];
  function timed(ms, limit, busyShare, what, ceiling = Infinity) {
    const share = `${Math.round(busyShare * 100)}% CPU busy`;
    if (ms > ceiling) return check(false, `${what} in ${ms} ms (over the ${ceiling} ms ceiling that holds under any load; ${share})`);
    if (ms <= limit) return check(true, `${what} in ${ms} ms (<= ${limit}; ${share})`);
    if (busyShare < QUIET_BUSY_SHARE) return check(false, `${what} in ${ms} ms (<= ${limit}; machine quiet, ${share})`);
    const line = `${what} in ${ms} ms (<= ${limit}), not failed: machine busy (${share} >= ${Math.round(QUIET_BUSY_SHARE * 100)}%)`;
    console.log(`SLOW ${line}`);
    slow.push(line);
  }
  return { timed, slow };
}
