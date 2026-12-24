import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  // Awaits none of its calls, so it ends while three of them still wait for room.
  code: 'export default (lines, host) => { for (const line of lines) host.save(line) }',
  input: ['a', 'b', 'c', 'd', 'e'],
  host: { save: (line) => console.log('saved', line) }, // For 'a' and 'b'.
  limits: { hostCalls: 2 },
});

if (result.callsNotSent === undefined) console.warn('some calls may be missing, nobody knows how many');
else if (result.callsNotSent > 0) console.warn(`${result.callsNotSent} calls never reached us`); // 3

await isotape.close();
