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
  /** What the system says about a process. Undefined if it has ended meanwhile. */
  const look = (id) => {
    let status;
    try {
      status = readFileSync(`/proc/${id}/status`, 'utf8');
    } catch {
      return undefined;
    }
    const the = (name) => new RegExp(`^${name}:\\s+(\\S+)$`, 'm').exec(status)?.[1];
    // How many filters on system calls it is under. Linux before 5.9 says only whether there is one: mode 2 is a filter.
    const count = the('Seccomp_filters');
    return { name: the('Name'), parent: Number(the('PPid')), counts: count !== undefined, filters: Number(count ?? the('Seccomp') === '2') };
  };
  const inside = await run('export default (_, host) => host.look()', {
    host: {
      look: () => {
        // A container has a filter of its own already.
        const self = look('self');
        const all = readdirSync('/proc').filter((id) => /^\d+$/.test(id)).map((id) => ({ id: Number(id), ...look(id) }));
        const ours = all.filter(({ name }) => name === 'isotape-worker');
        const starters = ours.filter(({ parent }) => parent === process.pid);
        const workers = ours.filter(({ parent }) => starters.some(({ id }) => id === parent));
        const more = (some) => some.map(({ filters }) => filters - self.filters);
        return { counts: self.counts, starters: more(starters), workers: more(workers) };
      },
    },
  });
  assert.equal(inside.status, 'ok');
  const { counts, starters, workers } = inside.value;
  const said = JSON.stringify(inside.value);
  assert.deepEqual(starters, [1], said);
  // That of the process that started it, and its own.
  assert.ok(workers.length > 0 && workers.every((more) => more === (counts ? 2 : 1)), said);
}

await isotape.close();
console.log('hostile programs: held');
