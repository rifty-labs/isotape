/**
 * Gets what the harness needs. Everything comes with a pinned checksum. Node and the packages land under
 * `bench/compare`, and no install script runs. What Cargo needs for isotape lands where it does for every build.
 */
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const HERE = dirname(fileURLToPath(import.meta.url));
export const ROOT = join(HERE, "../..");
export const CACHE = join(HERE, ".cache");

const PLATFORM = `${process.platform}-${process.arch}`;

/** From https://nodejs.org/dist/v26.15.1/SHASUMS256.txt. isolated-vm's README names Node 26 for its version 7. */
export const NODE = { version: "26.15.1", sha256: "1866b4e5a0116e006cdffd40c32980429760613406df18fa5e8900efd0a662cd" };

/** Temurin, the JDK of Eclipse, from https://github.com/adoptium/temurin25-binaries/releases. GraalVM's isolate brings the engine. */
const JDK = {
  version: "25.0.5.1+2",
  url: "https://github.com/adoptium/temurin25-binaries/releases/download/jdk-25.0.5.1%2B2/OpenJDK25U-jdk_x64_linux_hotspot_25.0.5.1_2.tar.gz",
  sha256: "760f91b22c3efc9bd1b64ff950598231be82928cc807e30691a0e7a2995a62c0",
};

/**
 * From Maven Central, with the checksums it publishes. The community build of GraalVM's JavaScript isolate (MIT and UPL,
 * from 25.1 on), what it needs, and a reader of JSON for the harness's own service.
 */
export const GRAALVM = "25.6.5.1";
const JARS: Readonly<Record<string, string>> = {
  [`org/graalvm/polyglot/polyglot/${GRAALVM}`]: "c7cf6d7ba949b2eb203aa7b6100bee560c02318da019368d0c9ffb49f7c52608",
  [`org/graalvm/js/js-isolate-linux-amd64-community/${GRAALVM}`]: "7fafce2a16fc69110ef6e0ee67ee358f5d3c940f7cfa1439ff487417ba7119b3",
  [`org/graalvm/truffle/truffle-api/${GRAALVM}`]: "2f4a0b4f619ba365a224c1188b9eed6337d53a50e6ed2a8d011b8a54a2f94478",
  [`org/graalvm/sdk/nativebridge/${GRAALVM}`]: "9bb942ac17a2889e0d84d0e78f5ffe77c03f3369b1c9e5aa639afee70536c4af",
  [`org/graalvm/sdk/jniutils/${GRAALVM}`]: "357d953343514e3a327a866403e80fb543a95b5573bc4b20e0bba38a2bd20e3c",
  [`org/graalvm/sdk/collections/${GRAALVM}`]: "454efeda311a2bc21e925e081fc8defade37590283f33c9deac28ac63c89aada",
  [`org/graalvm/sdk/nativeimage/${GRAALVM}`]: "b8a605d481583ecdc6c5d03f3fb2ffd21f374a68bc2d5908fa60dd61f280069b",
  [`org/graalvm/sdk/word/${GRAALVM}`]: "d6b960c860ce640c360721bebb619545ffa799298858dae7716dee7fd71a69b8",
  "com/google/code/gson/gson/2.15.0": "96d3dd843dc2911de01cdabcd50064cb9e860353102a0a78c96fd833d396fc7d",
};

/** The hash of the prebuilt V8, as `bench/src/main.rs` finds it. */
function v8Hash(): string {
  const file = "librusty_v8_ptrcomp_release_x86_64-unknown-linux-gnu.a.gz";
  const line = readFileSync(join(ROOT, ".cargo/v8/SHA256SUMS"), "utf8").split("\n").find((line) => line.endsWith(`  ${file}`));
  if (line === undefined) throw new Error(`.cargo/v8/SHA256SUMS has no ${file}`);
  return line.slice(0, 64);
}

export interface Tools {
  readonly node: string;
  /** The baseline of `bench/`. */
  readonly bench: string;
  /** Starts the service in `graalvm/`: a program and its arguments. Not there if GraalVM takes no part. */
  readonly java?: readonly [string, ...string[]];
}

/** Nothing of your shell gets to a candidate, a compiler or the package manager, but what they need to start. */
export function environment(more: Record<string, string> = {}): Record<string, string> {
  const kept = ["HOME", "PATH", "TMPDIR", "CARGO_HOME", "RUSTUP_HOME", "HTTPS_PROXY", "https_proxy"];
  return { ...Object.fromEntries(kept.flatMap((name) => (process.env[name] ? [[name, process.env[name]]] : []))), ...more };
}

const TEMPORARY = join(CACHE, "tmp");

/** For a service: what the candidates unpack, compile and leave lying about stays here, too. */
export const serviceEnvironment = () => environment({ XDG_CACHE_HOME: join(CACHE, "home"), TMPDIR: TEMPORARY });

/** Some candidates clear their temporary files up when they are closed, and the harness ends every service at once. */
export function emptyTemporary(): void {
  rmSync(TEMPORARY, { recursive: true, force: true });
  mkdirSync(TEMPORARY, { recursive: true });
}

/** `afresh`: installs the packages and builds isotape again, whatever is there. */
export async function setUp(afresh: boolean): Promise<Tools> {
  if (PLATFORM !== "linux-x64") throw new Error(`The comparison runs on linux-x64 only for now, and this is ${PLATFORM}.`);
  emptyTemporary();
  const [nodeFolder, jdk, ...jars] = await Promise.all([
    unpacked(`node-v${NODE.version}-${PLATFORM}`, `https://nodejs.org/dist/v${NODE.version}/node-v${NODE.version}-${PLATFORM}.tar.gz`, NODE.sha256),
    unpacked(`jdk-${JDK.version}`, JDK.url, JDK.sha256),
    ...Object.entries(JARS).map(([path, sha256]) => jar(path, sha256)),
  ]);
  const node = join(nodeFolder!, "bin/node");
  installPackages(node, afresh);
  return { node, bench: buildIsotape(afresh), java: javaService(jdk!, jars) };
}

/** Isotape's worker and the baseline of `bench/`, whose path it gives. */
export function buildIsotape(afresh: boolean): string {
  refuseCargoSettings();
  const cargo = (...args: string[]) =>
    execFileSync("cargo", args, { cwd: ROOT, env: environment({ RUSTY_V8_ARCHIVE_SHA256: v8Hash() }), stdio: "inherit" });
  // As `bench/` does. Cargo goes by the times of files, and does not see a source dated before the last build. `v8` checks
  // its download only when it is built.
  if (afresh) cargo("clean", "--locked", "--release", "--workspace", "-p", "v8");
  cargo("build", "--locked", "--release", "-p", "isotape-worker", "-p", "isotape-bench");
  return join(ROOT, "target/release/isotape-bench");
}

/** As `bench/` does: they can change the build, or put it elsewhere, and an older one would be measured as this commit's. */
function refuseCargoSettings(): void {
  const above = [ROOT];
  while (dirname(above[0]!) !== above[0]) above.unshift(dirname(above[0]!));
  const folders = [process.env.CARGO_HOME ?? join(homedir(), ".cargo"), ...above.map((folder) => join(folder, ".cargo"))];
  // Ours says which V8 to take, and is in the commit.
  const ours = join(ROOT, ".cargo/config.toml");
  const files = folders.flatMap((folder) => [join(folder, "config.toml"), join(folder, "config")]);
  const found = files.find((file) => file !== ours && existsSync(file));
  if (found) throw new Error(`${found} can change how isotape is built. Move it away and start again.`);
}

/** What is there, if its checksum is right. */
async function fetched(url: string, sha256: string): Promise<Buffer> {
  console.error(`Fetching ${url}`);
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url} answered ${response.status}`);
  const bytes = Buffer.from(await response.arrayBuffer());
  const found = createHash("sha256").update(bytes).digest("hex");
  if (found !== sha256) throw new Error(`${url} has the checksum ${found}, not ${sha256}. It was not used.`);
  return bytes;
}

/** A folder with the archive's contents. It is there only if the checksum was right. */
async function unpacked(name: string, url: string, sha256: string): Promise<string> {
  const folder = join(CACHE, name);
  if (existsSync(folder)) return folder;
  const bytes = await fetched(url, sha256);
  const part = `${folder}.part`;
  rmSync(part, { recursive: true, force: true });
  mkdirSync(part);
  execFileSync("tar", ["-xz", "--strip-components=1", "-C", part], { input: bytes });
  renameSync(part, folder);
  return folder;
}

/** `path` is group, name and version, as Maven Central has it. */
async function jar(path: string, sha256: string): Promise<string> {
  const [version, name] = path.split("/").reverse();
  const file = join(CACHE, "jars", `${name}-${version}.jar`);
  if (existsSync(file)) return file;
  const bytes = await fetched(`https://repo1.maven.org/maven2/${path}/${name}-${version}.jar`, sha256);
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(`${file}.part`, bytes);
  renameSync(`${file}.part`, file);
  return file;
}

/** Compiles `graalvm/Service.java`. GraalVM's guide recommends the module path. */
function javaService(jdk: string, jars: readonly string[]): [string, ...string[]] {
  const modules = ["-p", jars.join(":"), "--add-modules", "org.graalvm.polyglot,com.google.gson"];
  const classes = join(CACHE, "graalvm-service");
  execFileSync(join(jdk, "bin/javac"), [...modules, "-nowarn", "-d", classes, join(HERE, "graalvm/Service.java")], {
    env: environment(),
    stdio: ["ignore", "inherit", "ignore"],
  });
  return [join(jdk, "bin/java"), ...modules, "--enable-native-access=org.graalvm.truffle", "-cp", classes, "Service"];
}

/** `npm ci` checks every package against the hash in the lock file. */
function installPackages(node: string, afresh: boolean): void {
  const lock = readFileSync(join(HERE, "package-lock.json"), "utf8");
  const stamp = join(HERE, "node_modules/.isotape-compare");
  if (!afresh && existsSync(stamp) && readFileSync(stamp, "utf8") === lock) return;
  const npm = join(dirname(node), "../lib/node_modules/npm/bin/npm-cli.js");
  execFileSync(node, [npm, "ci", "--ignore-scripts", "--no-audit", "--no-fund"], {
    cwd: HERE,
    env: environment({ npm_config_cache: join(CACHE, "npm"), npm_config_userconfig: "/dev/null" }),
    stdio: "inherit",
  });
  writeFileSync(stamp, lock);
}
