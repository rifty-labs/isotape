import { Isotape } from 'isotape';

// Listen before the first run or prepare. A service should stop taking traffic on this warning.
process.on('warning', (warning: NodeJS.ErrnoException) => {
  if (warning.code !== 'ISOTAPE_NO_MEMORY_GROUPS') return;
  console.error('Not ready.', warning.code, warning.message);
  process.exitCode = 1; // Fail this deployment check even if the program succeeds.
});

await using isotape = new Isotape({ memoryGroups: { keepForServiceMiB: 512 } });
const result = await isotape.run({
  tenant: 'deployment-check',
  code: 'export default (x) => x * 2',
  input: 21,
});
if (result.status !== 'ok' || result.value !== 42) throw new Error(JSON.stringify(result));
console.log(result.value); // Even 42 with no warning does not prove the worker had a limit.
