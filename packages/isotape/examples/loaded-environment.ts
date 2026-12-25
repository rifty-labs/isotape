import { Isotape } from 'isotape';

await using isotape = new Isotape();

// Nearly every run needs it, so it may take memory between runs.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.prices = new Map(Array.from({ length: 200_000 }, (_, i) => ['item-' + i, i]));
  `,
  keepReady: 'everything',
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (item) => prices.get(item)',
  input: 'item-1250',
}); // result.value is 1250
