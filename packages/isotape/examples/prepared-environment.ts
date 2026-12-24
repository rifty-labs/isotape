import { Isotape } from 'isotape';

await using isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    globalThis.formatPrice = (cents) => (cents / 100).toFixed(2) + ' EUR';
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (cents) => formatPrice(cents)',
  input: 1250,
}); // result.value is '12.50 EUR'
