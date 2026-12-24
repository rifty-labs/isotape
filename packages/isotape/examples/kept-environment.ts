import { homedir } from 'node:os';
import { join } from 'node:path';
import { Isotape } from 'isotape';

await using isotape = new Isotape({ cacheDirectory: join(homedir(), '.cache', 'price-service') });

// The first start of the service runs this setup. Later ones read what it left.
const environment = await isotape.prepare({
  trustedCode: `
    globalThis.prices = new Map(Array.from({ length: 10_000 }, (_, i) => ['article-' + i, i * 5]));
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: 'export default (article) => prices.get(article)',
  input: 'article-250',
}); // result.value is 1250
