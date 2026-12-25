import { Isotape } from 'isotape';

await using isotape = new Isotape({ maxProcesses: 2 });

// Three customers take turns, and there is room for the processes of two.
for (let turn = 0; turn < 4; turn++) {
  for (const tenant of ['customer-1', 'customer-2', 'customer-3']) {
    await isotape.run({ tenant, code: 'export default 1' });
  }
}

// These are since the start. In a service, subtract the numbers of a minute ago.
const { runs, processesEndedForOthers } = isotape.counts(); // 12 and 10
if (processesEndedForOthers > runs / 10) {
  console.warn('Many runs wait for a new process: raise maxProcesses');
}
