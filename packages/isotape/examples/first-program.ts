import { Isotape } from 'isotape';

const isotape = new Isotape();

const result = await isotape.run({
  tenant: 'customer-42',
  code: 'export default (name) => `Hello, ${name}!`',
  input: 'Ada',
});

if (result.status === 'ok') console.log(result.value); // Hello, Ada!

await isotape.close();
