import { Isotape } from 'isotape';

await using isotape = new Isotape();
const table = await isotape.shareBytes(new Uint8Array(64 * 1024 * 1024));

const run = () =>
  isotape.run({
    tenant: 'customer-42',
    code: `
      export default ({ table }) => {
        const before = table[0];
        table[0] = 99;
        return before;
      }
    `,
    input: { table },
  });

await run();
const second = await run(); // second.value is 0: the first run wrote to its own copy
