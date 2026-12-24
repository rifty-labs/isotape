import { IsotapeError } from "./errors.ts";

/** The oldest Node of the 24 line that works, and the oldest one after that line. `engines` in package.json says the same. */
export const OLDEST_NODE = ["24.14.1", "25.8.2"] as const;

/** Throws for a Node that is too old. A package manager only warns about it, or says nothing. */
export function checkNode(version: string = process.versions.node): void {
  const [line, next] = OLDEST_NODE;
  if (isAtLeast(version, version.startsWith("24.") ? line : next)) return;
  throw new IsotapeError(
    "ISOTAPE_UNSUPPORTED_NODE",
    `This is Node ${version}. isotape needs Node 24 from ${line} on, or ${next} or newer: install one of them. ` +
      "In some older versions a program can choose strings that make your service slow (CVE-2025-27209, CVE-2026-21717), " +
      "and on the others isotape is not tested.",
  );
}

function isAtLeast(version: string, oldest: string): boolean {
  const [found, wanted] = [version, oldest].map((text) => text.split(/[.-]/, 3).map(Number)) as [number[], number[]];
  const differs = wanted.findIndex((part, index) => part !== found[index]);
  return differs === -1 || found[differs]! > wanted[differs]!;
}
