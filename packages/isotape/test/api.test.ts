/** What the documentation shows is what the package has. */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import * as isotape from "isotape";

const read = (path: string) => readFileSync(new URL(`../../../${path}`, import.meta.url), "utf8");
const blocks = (text: string, kind: string) =>
  [...text.matchAll(/^```(.*)\n([^]*?)^```$/gm)].filter((match) => match[1] === kind).map((match) => match[2]!);

test("the types are those of docs/api.md, word for word", () => {
  const source = read("packages/isotape/src/types.ts") + read("packages/isotape/src/errors.ts");
  const declarations = blocks(read("docs/api.md"), "ts signature").flatMap((block) => block.trim().split(/\n\n(?=\/\*\*|export)/));
  const classes: string[] = [];
  for (const declaration of declarations) {
    const name = /export class (\w+)/.exec(declaration)?.[1];
    if (name !== undefined) classes.push(name);
    else assert.ok(source.includes(declaration), `not in the source as documented:\n${declaration}`);
  }
  assert.ok(declarations.length > 20);
  assert.deepEqual(classes.sort(), Object.keys(isotape).sort());
});

test("the examples of the README are the files that run here", () => {
  const examples = blocks(read("README.md"), "ts");
  for (const [i, file] of ["first-program.ts", "customer-functions.ts", "agent-turns.ts", "own-runtime.ts"].entries()) {
    assert.equal(examples[i], read(`packages/isotape/examples/${file}`), file);
  }
});
