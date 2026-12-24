import { statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { IsotapeError } from "./errors.ts";

/** The worker's program file: of the two builds of this repository, the newer one. */
export function workerBinary(): string {
  const { platform, arch } = process;
  if (!["linux-x64", "darwin-arm64"].includes(`${platform}-${arch}`)) {
    throw new IsotapeError(
      "ISOTAPE_UNSUPPORTED_PLATFORM",
      `There is no isotape worker for ${platform}-${arch}. Supported: linux-x64 with glibc, darwin-arm64 (macOS 15.8 or newer).`,
    );
  }
  const [debug, release] = ["debug", "release"].map((build) => {
    const file = fileURLToPath(new URL(`../../../target/${build}/isotape-worker`, import.meta.url));
    return { file, built: statSync(file, { throwIfNoEntry: false })?.mtimeMs ?? 0 };
  }) as [{ file: string; built: number }, { file: string; built: number }];
  return release.built > debug.built ? release.file : debug.file;
}
