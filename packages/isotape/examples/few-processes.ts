import { Isotape } from 'isotape';

// Never more than 4 processes for runs, whatever the programs do.
await using isotape = new Isotape({ keepReady: 'nothing', maxProcesses: 4, maxRuns: 3 });

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (x) => x * 2',
  input: 21,
}); // result.value is 42
