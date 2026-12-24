// Compiles the examples of the README against the packed main package, as a strict project of a user does.
import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { REPOSITORY } from "./version.ts";

const HERE = join(REPOSITORY, "packages/packaging");
const project = mkdtempSync(join(tmpdir(), "isotape-types-"));
try {
  mkdirSync(join(project, "node_modules"));
  cpSync(join(HERE, "dist/isotape"), join(project, "node_modules/isotape"), { recursive: true });
  symlinkSync(join(HERE, "node_modules/@types"), join(project, "node_modules/@types"));
  const readme = readFileSync(join(HERE, "dist/isotape/README.md"), "utf8");
  const examples = [...readme.matchAll(/```ts\n(.*?)```/gs)].map(([, code]) => code!);
  if (examples.length === 0) throw new Error("the README has no examples");
  examples.forEach((code, i) => writeFileSync(join(project, `example-${i}.ts`), code));
  writeFileSync(join(project, "package.json"), '{ "type": "module" }');
  for (const [module, moduleResolution] of [["nodenext", "nodenext"], ["esnext", "bundler"]]) {
    const compilerOptions = { module, moduleResolution, target: "es2024", strict: true, noEmit: true, types: ["node"] };
    writeFileSync(join(project, "tsconfig.json"), JSON.stringify({ compilerOptions }));
    execFileSync(process.execPath, [join(HERE, "node_modules/typescript/bin/tsc"), "-p", project], { stdio: "inherit" });
  }
  console.log(`${examples.length} examples fit`);
} finally {
  rmSync(project, { recursive: true });
}
