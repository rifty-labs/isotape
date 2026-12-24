// Hostile programs under the default sandbox. Copied into a project that has nothing but the installed package.
import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { Isotape } from 'isotape';

const ALL = 16; // The heaps of 20 fit into one process.
const isotape = new Isotape({ maxRunsPerTenant: ALL });
// So that a slow machine reaches the limit that is meant, and not one of time before it.
const patient = { cpuMs: 60_000, wallMs: 60_000 };
const run = (code, more) => isotape.run({ tenant: 'attacker', code, ...more });

const loop = await run('export default () => { for (;;); }', { limits: { cpuMs: 200 } });
assert.equal(loop.limit, 'cpu', JSON.stringify(loop));

const memory = await run('export default () => { const all = []; for (;;) all.push(new Array(1000).fill(all.length)); }', { limits: patient });
assert.equal(memory.limit, 'memory', JSON.stringify(memory));

// Many at once: none goes on before all are there, and then all make garbage. Threads that get in each other's way ask the
// system for things a single one does not, and the sandbox has to know them all.
const busy = `export default async (i, host) => {
  await host.meet();
  const kept = [];
  for (let n = 0; n < 200_000; n++) kept[n % 1000] = new Array(100).fill(n);
  return i;
}`;
const met = Promise.withResolvers();
let here = 0;
const host = { meet: () => (++here === ALL && met.resolve(), met.promise) };
const many = await Promise.all(Array.from({ length: ALL }, (_, i) => run(busy, { input: i, host, limits: patient })));
assert.deepEqual(many.map((result) => result.value), [...many.keys()], JSON.stringify(many.find(({ status }) => status !== 'ok')));

const way = "export default () => [].constructor.constructor('return [typeof process, typeof require]')()";
const out = await run(way);
assert.deepEqual(out.value, ['undefined', 'undefined']);

if (process.platform === 'linux') {
  /** How many filters on system calls a process is under. A container has one of its own already. */
  const filters = (process) => {
    const status = readFileSync(`/proc/${process}/status`, 'utf8');
    // Linux before 5.9 says only whether there is one. Mode 2 is a filter.
    const [, count] = /^Seccomp_filters:\s+(\d+)$/m.exec(status) ?? [];
    return count === undefined ? Number(/^Seccomp:\s+2$/m.test(status)) : Number(count);
  };
  const inside = await run('export default (_, host) => host.look()', {
    host: {
      look: () => {
        const workers = readdirSync('/proc').filter((id) => {
          try {
            return /^\d+$/.test(id) && readFileSync(`/proc/${id}/comm`, 'utf8').startsWith('isotape-worker');
          } catch {
            return false; // It has ended meanwhile.
          }
        });
        return workers.map((id) => filters(id) - filters('self'));
      },
    },
  });
  assert.equal(inside.status, 'ok');
  assert.ok(inside.value.length > 0 && inside.value.every((more) => more === 1), `filters: ${inside.value}`);
}

await isotape.close();
console.log('hostile programs: held');
