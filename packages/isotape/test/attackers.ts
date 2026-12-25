import { chmodSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after } from "node:test";
import { workerBinary } from "../src/binary.ts";
import { Starter } from "../src/starter.ts";

const folder = mkdtempSync(join(tmpdir(), "isotape-"));
after(() => rmSync(folder, { recursive: true }));

export function attacker(name: string): string {
  const file = join(folder, name.replaceAll(" ", "-"));
  // Once: the starter may be starting it for the test before this one, and then the system lets nobody write to it.
  if (existsSync(file)) return file;
  // The process starts with an empty environment, so nothing can look for `node`.
  writeFileSync(file, `#!/bin/sh\nexec '${process.execPath}' '${import.meta.dirname}/attacker.ts' '${name}'\n`);
  chmodSync(file, 0o755);
  return file;
}

/** Starts attackers instead of workers. */
export const starterOf = (name: string) => new Starter(workerBinary(), attacker(name));
