import { Isotape } from 'isotape';

const isotape = new Isotape();

// Your own code: it runs once, and every turn starts from the state it leaves.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.average = (list) => list.reduce((sum, n) => sum + n, 0) / list.length;
  `,
});

export async function runTurns(agentId: string, turns: string[], signal: AbortSignal) {
  let memory: unknown = {};
  for (const code of turns) {
    const result = await isotape.run({
      tenant: agentId, // unique across all your customers, not only within one
      environment,
      code, // for example: export default (memory) => ({ ...memory, mean: average([1, 2, 3]) })
      input: memory,
      signal,
    });
    if (result.status === 'cancelled') break;
    if (result.status === 'ok') memory = result.value;
    console.log(result.status, result.output.stdout);
  }
  return memory;
}
