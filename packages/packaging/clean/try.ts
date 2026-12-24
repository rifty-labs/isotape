/** A program that says what the first use of isotape says. */
export const TRY = `
import { Isotape } from 'isotape';
try {
  const isotape = new Isotape();
  if (process.argv[2] === 'run') {
    await isotape.run({ tenant: 'a', code: 'export default () => 1' });
    await isotape.close();
  }
  console.log('no error');
} catch (error) {
  console.log(error.code + ': ' + error.message);
}
`;
