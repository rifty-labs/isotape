// THROWAWAY. Who takes processor time while a command runs: node who.mjs <command> [argument …]
// "own" is what a parent hears of a command and of all below it that were waited for, as the harness counts it.
import { execFileSync, spawnSync } from "node:child_process";
import { cpus } from "node:os";

const seconds = (text) => {
  const [days, rest] = text.includes("-") ? text.split("-") : ["0", text];
  return Number(days) * 86400 + rest.split(":").reduce((sum, part) => sum * 60 + Number(part), 0);
};
const all = () => {
  const found = new Map();
  for (const line of execFileSync("ps", ["-axo", "pid=,time=,comm="], { encoding: "utf8", env: { ...process.env, LC_ALL: "C" } }).trim().split("\n")) {
    const [, pid, time, name] = /^\s*(\d+)\s+(\S+)\s+(.*)$/.exec(line);
    found.set(pid, { time: seconds(time), name: name.split("/").at(-1) });
  }
  return found;
};
const busy = () => cpus().reduce((sum, { times }) => sum + times.user + times.sys + times.nice + times.irq, 0) / 1000;

const [, , command, ...args] = process.argv;
const before = all();
const [busyBefore, begun] = [busy(), Date.now()];
const { stderr, status } = spawnSync("/usr/bin/time", ["-p", command, ...args], { encoding: "utf8", stdio: ["ignore", "ignore", "pipe"] });
const [took, wall] = [busy() - busyBefore, (Date.now() - begun) / 1000];
const after = all();
const own = ["user", "sys"].reduce((sum, name) => sum + Number(new RegExp(`^${name}\\s+([\\d.,]+)`, "m").exec(stderr)[1].replace(",", ".")), 0);
console.log(`${status === 0 ? "" : `ENDED WITH ${status}\n${stderr}\n`}${wall.toFixed(0)} s; all processors ${(took / wall).toFixed(3)}, own ${(own / wall).toFixed(3)}, others ${((took - own) / wall).toFixed(3)}`);
const rest = [...after].map(([pid, { time, name }]) => [name, (time - (before.get(pid)?.time ?? 0)) / wall]).filter(([, part]) => part >= 0.002).sort((a, b) => b[1] - a[1]);
console.log(`those that ps sees before and after: ${rest.reduce((sum, [, part]) => sum + part, 0).toFixed(3)}\n${rest.slice(0, 15).map(([name, part]) => `  ${part.toFixed(3)} ${name}`).join("\n")}`);
