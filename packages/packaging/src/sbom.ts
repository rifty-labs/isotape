// A list of what is in a worker, for programs that look for known holes in it (CycloneDX 1.6).
import { cratesInside, readV8Notices } from "./licences.ts";
import { WORKER_PACKAGES } from "../../isotape/src/binary.ts";

export function sbom(system: string, version: string): object {
  const crates = cratesInside(system);
  const v8 = crates.find(({ name }) => name === "v8")!;
  const libraries = readV8Notices().inside.map(({ name, licence }) => ({
    type: "library",
    "bom-ref": `v8@${v8.version}/${name}`,
    name,
    // They have no release of their own in there. What tells which source it is, is the version of the crate.
    version: `as in the v8 crate ${v8.version}`,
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
