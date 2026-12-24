/** A program that says what the first use of isotape says. With `run` it also runs a program, which has to end well. */
export const TRY = `
import { Isotape } from 'isotape';
try {
  const isotape = new Isotape();
  if (process.argv[2] === 'run') {
    const result = await isotape.run({ tenant: 'a', code: 'export default () => 1' });
    await isotape.close();
    // A program that was lost throws nothing here.
    if (result.status !== 'ok' || result.value !== 1) throw { code: 'NOT OK', message: JSON.stringify(result) };
  }
  console.log('no error');
} catch (error) {
  console.log(error.code + ': ' + error.message);
}
`;
