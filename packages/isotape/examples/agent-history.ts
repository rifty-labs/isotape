// From this directory: node agent-history.ts
import { Isotape } from 'isotape';

const maxAppend = 64 * 1024;

// Keep one of these per active agent. Give each a unique tenant across all customers.
// Budget 1.25 MiB per history, even while empty. Drop the function when the agent ends.
export function agentTurn(isotape: Isotape, tenant: string) {
  const history = new Uint8Array(20 * maxAppend);
  let version = 0; // The filled length. Every accepted addition increases it.
  let busy = false;

  return async function turn(code: string, signal?: AbortSignal) {
    if (busy) return { status: 'busy' } as const;
    if (version === history.length) return { status: 'full' } as const;
    busy = true;
    try {
      const result = await isotape.run({
        tenant,
        code,
        input: { version, history: history.subarray(0, version) },
        signal,
        limits: { valueBytes: maxAppend + 1024, outputBytes: 0 }, // Room for the object and its keys too.
      });
      // Pass on error, limit, lost or cancelled. A rejected run also leaves history alone.
      if (result.status !== 'ok') return result;
      if (signal?.aborted) return { status: 'cancelled' } as const;

      const bytes = addition(result.value, version);
      if (!bytes) return { status: 'invalid' } as const;
      if (bytes.length > history.length - version) return { status: 'full' } as const;

      history.set(bytes, version);
      version += bytes.length;
      return { status: 'appended', version } as const;
    } finally {
      busy = false;
    }
  };
}

// The program chooses the bytes. Treat them as untrusted even after checking the envelope.
function addition(value: unknown, version: number) {
  if (typeof value !== 'object' || value === null) return;
  if (!('version' in value) || value.version !== version) return;
  if (!('append' in value) || !(value.append instanceof Uint8Array)) return;
  if (Object.keys(value).length !== 2 || !value.append.length || value.append.length > maxAppend) return;
  return value.append;
}

export async function twentyTurns(isotape: Isotape) {
  const turn = agentTurn(isotape, 'customer-42/agent-1');
  let inputBytes = 0;
  let appendedBytes = 0;
  for (let i = 0; i < 20; i++) {
    const result = await turn(`
      export default ({ version, history }) => {
        const size = ${maxAppend};
        if (globalThis.seen || history.length !== ${i} * size) throw Error('wrong start');
        globalThis.seen = true;
        for (let j = 0; j < history.length; j++) {
          if (history[j] !== 1 + Math.floor(j / size)) throw Error('wrong history');
        }
        history.fill(0); // Only this program sees the change.
        return { version, append: new Uint8Array(size).fill(${i + 1}) };
      }
    `);
    if (result.status !== 'appended') throw Error(`Turn ${i + 1} stopped (${result.status})`);
    inputBytes += appendedBytes;
    appendedBytes = result.version;
  }
  return { inputBytes, appendedBytes };
}

if (import.meta.main) {
  await using isotape = new Isotape();
  // Binary payloads only. subarray makes a view, but run still copies the whole filled prefix
  // each time (11.875 MiB in total). The worker sends 1.25 MiB back through the bridge.
  // Beyond those transfers, set copies just those 1.25 MiB into history, once.
  // See docs/protocol.md#copies for the copies in the bridge itself.
  console.log(await twentyTurns(isotape));
}
