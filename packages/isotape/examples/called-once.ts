import { Isotape } from 'isotape';

await using isotape = new Isotape();

const environment = await isotape.prepare({
  trustedCode: `
    const escape = (text) => text.replace(/[&<]/g, (c) => (c === '&' ? '&amp;' : '&lt;'));
    globalThis.render = (template, values) =>
      template.replace(/[$][a-z]+/g, (found) => escape(String(values[found.slice(1)])));

    // Once, with invented values: now both functions are compiled in what every run starts from.
    render('Hello $name', { name: 'A & B' });
  `,
});

const result = await isotape.run({
  tenant: 'customer-42',
  environment,
  code: `export default (order) => render('<b>$article</b>', order)`,
  input: { article: 'Nuts & bolts' },
}); // result.value is '<b>Nuts &amp; bolts</b>'
