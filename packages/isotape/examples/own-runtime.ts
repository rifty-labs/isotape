import { readFile } from 'node:fs/promises';
import { Isotape } from 'isotape';

const isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    globalThis.runWithFiles = (program, files) => {
      const readText = (name) => {
        if (!Object.hasOwn(files, name)) throw new Error('no such file: ' + name);
        return new TextDecoder().decode(files[name]);
      };
      return new Function('readText', program)(readText);
    };
  `,
});

// Stored once here, and once in each worker process that uses them. Each run sees the bytes as its own:
// a write is visible to that run only.
// Pages a run writes to are copied, and that memory comes on top of its limits.
const cities = await isotape.shareBytes(await readFile('cities.json'));

export function runScript(tenant: string, program: string) {
  return isotape.run({
    tenant,
    environment,
    code: 'export default ({ program, files }) => runWithFiles(program, files)',
    input: { program, files: { 'cities.json': cities } },
    limits: { heapMiB: 256 },
  });
}

await runScript('customer-42', `return JSON.parse(readText('cities.json')).length`);
