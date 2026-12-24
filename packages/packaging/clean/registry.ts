// A registry for npm, pnpm and yarn that knows the tarballs of one folder and nothing else.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { globSync, readdirSync, readFileSync } from "node:fs";
import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { join } from "node:path";

/** The folder with the tarballs. */
export const PACKED = process.env["PACKED"] ?? "/packages";

export interface Registry {
  readonly url: string;
  /** What was asked for and is not there. */
  readonly missing: string[];
  close(): void;
}

export async function openRegistry(folder = PACKED): Promise<Registry> {
  const missing: string[] = [];
  const documents = new Map<string, (url: string) => string>();
  const tarballs = new Map<string, Buffer>();
  for (const file of readdirSync(folder).filter((name) => name.endsWith(".tgz"))) {
    const manifest = JSON.parse(readFromTarball(join(folder, file), "package/package.json"));
    const bytes = readFileSync(join(folder, file));
    const { name, version } = manifest as { name: string; version: string };
    tarballs.set(`/-/${file}`, bytes);
    documents.set(name, (url) => {
      const dist = {
        tarball: `${url}/-/${file}`,
        integrity: `sha512-${createHash("sha512").update(bytes).digest("base64")}`,
        shasum: createHash("sha1").update(bytes).digest("hex"),
      };
      // Old enough for a package manager that leaves out what was published a moment ago.
      const time = { [version]: "2026-01-01T00:00:00.000Z" };
      const versions = { [version]: { ...manifest, _id: `${name}@${version}`, dist } };
      return JSON.stringify({ _id: name, name, "dist-tags": { latest: version }, versions, time });
    });
  }
  const server = createServer((request, response) => {
    const path = decodeURIComponent(request.url ?? "/");
    const tarball = tarballs.get(path);
    if (tarball !== undefined) return response.end(tarball);
    const document = documents.get(path.slice(1));
    if (document !== undefined) {
      response.setHeader("content-type", "application/json");
      return response.end(document(`http://127.0.0.1:${(server.address() as AddressInfo).port}`));
    }
    missing.push(path);
    response.statusCode = 404;
    return response.end("{}");
  });
  await new Promise<void>((done) => server.listen(0, "127.0.0.1", done));
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    missing,
    close: () => {
      server.close();
      server.closeAllConnections();
    },
  };
}

export function readFromTarball(tarball: string, file: string): string {
  return execFileSync("tar", ["-xzOf", tarball, file], { encoding: "utf8" });
}

/** The first example of the README that is in the package. */
export function firstExample(): string {
  const [tarball] = globSync("isotape-[0-9]*.tgz", { cwd: PACKED });
  const example = /## A first program\n[^#]*?```ts\n(.*?)```/s.exec(readFromTarball(join(PACKED, tarball!), "package/README.md"))?.[1];
  if (example === undefined) throw new Error("the README has no first example");
  return example;
}
