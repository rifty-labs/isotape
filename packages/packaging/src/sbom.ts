// A list of what is in a worker, for programs that look for known holes in it (CycloneDX 1.6).
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";
import { cratesInside, readV8Notices } from "./licences.ts";
import { sourcesOfV8 } from "./own-v8.ts";

/** As V8 says it, from its own `v8-version.h`: without a last number of 0. The number of the crate is another one. */
export function versionOfV8(header: string): string {
  const parts = ["V8_MAJOR_VERSION", "V8_MINOR_VERSION", "V8_BUILD_NUMBER", "V8_PATCH_LEVEL"].map((name) => {
    const part = new RegExp(`#define ${name} (\\d+)`).exec(header)?.[1];
    if (part === undefined) throw new Error(`v8-version.h has no ${name}`);
    return part;
  });
  if (parts[3] === "0") parts.pop();
  return parts.join(".");
}

interface Sbom {
  readonly components: readonly { readonly name: string; readonly version?: string }[];
  readonly [field: string]: unknown;
}

export function sbom(system: string, version: string): Sbom {
  const crates = cratesInside(system);
  const v8 = crates.find(({ name }) => name === "v8")!;
  const number = versionOfV8(readFileSync(join(sourcesOfV8(), "include/v8-version.h"), "utf8"));
  const libraries = readV8Notices().inside.map(({ name, licence }) => ({
    type: "library",
    "bom-ref": `v8@${v8.version}/${name}`,
    name,
    // The others are copies without a number. What tells which source they are, is the version of the crate.
    ...(name === "V8"
      ? { version: number, purl: `pkg:github/v8/v8@${number}` }
      : { description: `As in the v8 crate ${v8.version}` }),
    licenses: [{ license: { name: licence } }],
  }));
  return {
    bomFormat: "CycloneDX",
    specVersion: "1.6",
    version: 1,
    metadata: {
      component: { type: "application", "bom-ref": "worker", name: WORKER_PACKAGES[system]!.name, version },
    },
    components: [
      ...crates.map(({ name, version, license }) => ({
        type: "library",
        "bom-ref": `pkg:cargo/${name}@${version}`,
        name,
        version,
        purl: `pkg:cargo/${name}@${version}`,
        licenses: license === null ? [] : [{ expression: license.replaceAll("/", " OR ") }],
      })),
      ...libraries,
    ],
  };
}
