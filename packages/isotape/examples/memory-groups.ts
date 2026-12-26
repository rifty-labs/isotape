import { Isotape } from 'isotape';

// If the limit around the service is reached, it costs a worker process and not the service.
await using isotape = new Isotape({ memoryGroups: true });

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (x) => x * 2',
  input: 21,
}); // result.value is 42
