/** What isotape and others cost, and what each protects from. See README.md. */
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { cpus, release } from "node:os";
import { join } from "node:path";
import { attack, type Cell, type Damage, type Measure, measures, place, type Place, Places, reached, speedMeasure } from "./driver.ts";
import { show } from "./report.ts";
import { buildIsotape, emptyTemporary, HERE, ROOT, setUp } from "./setup.ts";
import { NOTHING, type Side, sides as sidesOf } from "./sides.ts";
import { ATTACKS, type Part, SPEEDS } from "./work.ts";

const USAGE = `What isotape and others cost, and what each protects from. See bench/compare/README.md.

usage: node bench/compare/compare.ts             measure everything and write a result
       node bench/compare/compare.ts cost        only what each costs: the first part of a result
       node bench/compare/compare.ts large       only what a large environment and large bytes cost: the second part
       node bench/compare/compare.ts protection  only what each protects from: the third part
       node bench/compare/compare.ts check       run everything once and check the results, no figures
       node bench/compare/compare.ts check NAME… the same for these alone; the names are the files in candidates/
       node bench/compare/compare.ts own         run only isotape and bare V8, without the others and hostile programs
       node bench/compare/compare.ts show FILE   print a result again`;

/** A result, as it is in the file. */
export interface Report {
  readonly format: 2;
  /** Not taken on a quiet machine. Every place that shows a figure says so. */
  readonly hint: true;
  readonly at: string;
  readonly commit: string;
  /** Missing: all parts were taken. In results from before there was a part "large" it can be missing for one part, too. */
  readonly part?: Part | undefined;
  readonly machine: string;
  readonly node: string;
  readonly starts: number;
  readonly sides: readonly { readonly name: string; readonly version: string; readonly call: string; readonly docs: string; readonly environment?: string; readonly readyBytes?: string; readonly warning?: string | undefined }[];
  /** Empty if only the other part was taken. */
  readonly speed: readonly {
    readonly title: string;
    readonly figures: Readonly<Record<string, string>>;
    /** For each side, one cell for each start. */
    readonly cells: readonly (readonly Cell[])[];
  }[];
  readonly places: readonly Place[];
  /** Empty if only the other part was taken. */
  readonly attacks: readonly {
    readonly title: string;
    /** Without any protection, one for each time. */
    readonly alone: readonly Damage[];
    /** For each side but bare V8, one for each time. */
    readonly damage: readonly (readonly Damage[])[];
  }[];
}

/** Each side starts so many services for each thing that is measured. */
const STARTS = 6;
/** So often each hostile program runs with each side. What it does can differ from time to time. */
const TIMES = 5;

const git = (...args: string[]) => execFileSync("git", args, { cwd: ROOT, encoding: "utf8" }).trim();

/** Cargo takes a `build.rs` or a program in `src/bin` without being told, and rustup `rust-toolchain`. As in `bench/`. */
const BUILT_WITH = [
  ":(top,glob)**/*.rs",
  ":(top)rust-toolchain",
  ...["target", "node_modules", ".cache"].map((folder) => `:(exclude,top,glob)**/${folder}/**`),
];

/** What is here, if it is a commit and nothing else. */
function cleanCommit(): string {
  if (git("status", "--porcelain", "--untracked-files=normal", "--", ".", ":!bench/compare/results") !== "") {
    throw new Error("There are local changes, and a result has to name its commit. Commit them and start again.");
  }
  const ignored = git("ls-files", "--others", "--ignored", "--exclude-standard", "--", ...BUILT_WITH);
  if (ignored !== "") throw new Error(`Git ignores ${ignored}, but cargo can build with it, and it is not in the commit. Move it away and start again.`);
  const hidden = git("ls-files", "-v", "--", ":/").split("\n").find((line) => !line.startsWith("H "));
  if (hidden !== undefined) {
    throw new Error(
      `Git is told not to look for changes in ${hidden.slice(2)}. "git update-index --really-refresh" and ` +
        `"git sparse-checkout disable" undo that. core.ignoreStat must be off.`,
    );
  }
  return git("rev-parse", "HEAD");
}

async function measure(part?: Part): Promise<void> {
  const commit = cleanCommit();
  const report = await run(STARTS, (line) => console.error(line), [], part);
  // Every service reads its files anew.
  if (cleanCommit() !== commit) throw new Error("The commit changed while it was measured. Leave the folder alone and start again.");
  const name = `${report.at.replace(/[-:]/g, "").slice(0, 15)}Z-linux-x64-${report.commit}${part ? `-${part}` : ""}`;
  mkdirSync(join(HERE, "results"), { recursive: true });
  const file = join(HERE, "results", name);
  writeFileSync(`${file}.json`, `${JSON.stringify(report, null, 1)}\n`);
  writeFileSync(`${file}.md`, show(report));
  console.log(show(report));
}

/** The same with two runs each. A wrong result ends it. Says nothing about time. */
async function check(only: readonly string[]): Promise<void> {
  const report = await run(1, (line) => console.error(line), only);
  console.log("\nThe program runs in");
  for (const [i, { process, filtered }] of report.places.entries()) {
    console.log(`  ${report.sides[report.sides.length - report.places.length + i]!.name}: ${process}, ${filtered ? "with a" : "no"} filter on system calls`);
  }
  for (const { title, alone, damage } of report.attacks) {
    console.log(`\n${title}`);
    const candidates = report.sides.slice(report.sides.length - damage.length);
    for (const [i, [each]] of ([alone, ...damage] as [Damage][]).entries()) {
      const name = i === 0 ? NOTHING.name : candidates[i - 1]!.name;
      console.log(`  ${name}: ${each.gotOut ? "GOT OUT, " : ""}${each.unclear ? "UNCLEAR, " : ""}${each.program} | neighbour ${each.neighbour} | service ${each.service} | next ${each.next}`);
    }
  }
  if (report.attacks.some(({ alone, damage }) => [alone, ...damage].flat().some(({ unclear }) => unclear))) {
    throw new Error('A program ended in a way that work.ts does not know, "UNCLEAR" above. Did it start at all?');
  }
  console.log("\nEverything ran, and every result of the first table was right.");
  console.log("What the hostile programs did stands above. The harness knows the words they were stopped with. The rest is for you to judge.");
}

/**
 * For every pull request: whether the harness still fits isotape and the baseline of `bench/`, which it asks in the words
 * of `bench/src/scenarios.rs`. With the Node that runs this, so that nothing has to be downloaded.
 */
async function own(): Promise<void> {
  const tools = { node: process.execPath, bench: buildIsotape(false) };
  emptyTemporary();
  const sides = sidesOf("").filter(({ candidate }) => candidate === undefined || candidate.startsWith("isotape"));
  const lines = SPEEDS.filter(({ pauseMs }) => pauseMs === 1).map(speedMeasure);
  const take = async (line: Measure, side: Side) => {
    const cell = await line.take(tools, side, true);
    if ("none" in cell) {
      if (side.candidate !== undefined) throw new Error(`it gave no figure: ${cell.none}`);
    } else if (!Object.values(cell).every(Number.isFinite)) throw new Error(`it gave no figure: ${JSON.stringify(cell)}`);
  };
  const tasks = lines.flatMap((line) => sides.map((side) => () => named(line.title, side, take(line, side))));
  await inTurn(tasks, CHECKED_AT_ONCE);
  console.log(`${sides.map(({ name }) => name).join(", ")}: every result was right.`);
}

/** So many services at once in a check, which looks at no time. When times are taken there is one. */
const CHECKED_AT_ONCE = 4;
/** What hostile programs do is no time either, but a machine that is too busy could look like a service that stands still. */
const ATTACKED_AT_ONCE = 2;
/** With those that only wait for what comes later. */
const SERVICES_AT_ONCE = 12;

/** Does the tasks in their order, so many at a time, and gives what they gave. */
async function inTurn<T>(tasks: readonly (() => Promise<T>)[], atOnce: number): Promise<T[]> {
  const results: T[] = [];
  let next = 0;
  const worker = async () => {
    while (next < tasks.length) {
      const mine = next++;
      results[mine] = await tasks[mine]!();
    }
  };
  await Promise.all(Array.from({ length: atOnce }, worker));
  return results;
}

/** An error says who it was and what was asked. */
const named = <T>(title: string, side: Side, work: Promise<T>): Promise<T> =>
  work.catch((error: unknown) => {
    throw new Error(`${side.name}, "${title}": ${error}`, { cause: error });
  });

async function run(starts: number, say: (line: string) => void, only: readonly string[] = [], part?: Part): Promise<Report> {
  const short = starts === 1;
  const tools = await setUp(!short);
  const commit = git("rev-parse", "--short", "HEAD");
  const every = sidesOf(commit);
  const unknown = only.find((name) => !every.some(({ candidate }) => candidate === name));
  if (unknown !== undefined) throw new Error(`There is no candidates/${unknown}.ts.`);
  const sides = only.length === 0 ? every : every.filter(({ candidate }) => candidate !== undefined && only.includes(candidate));
  const all = measures(part);
  const hostiles = part === undefined || part === "protection" ? ATTACKS : [];
  const atOnce = short ? CHECKED_AT_ONCE : 1;

  // First, because a Linux that cannot tell it stops the run.
  const candidates = sides.filter((side) => side.candidate !== undefined);
  const places = await inTurn(candidates.map((side) => () => named("where programs run", side, place(tools, side))), atOnce);

  const cells = all.map(() => sides.map((): Cell[] => []));
  const takes: (() => Promise<void>)[] = [];
  for (let start = 0; start < starts; start++) {
    for (const [m, measure] of all.entries()) {
      // Another one goes first each time, from all over the table, and every second time they go backwards.
      const first = Math.floor((start * sides.length) / starts);
      for (let turn = 0; turn < sides.length; turn++) {
        const s = (first + (start % 2 === 0 ? turn : sides.length - turn)) % sides.length;
        takes.push(async () => {
          say(`start ${start + 1} of ${starts}, ${sides[s]!.name}: ${measure.title}`);
          cells[m]![s]!.push(await named(measure.title, sides[s]!, measure.take(tools, sides[s]!, short)));
        });
      }
    }
  }
  await inTurn(takes, atOnce);

  const everybody = [NOTHING, ...candidates];
  const busy = new Places(ATTACKED_AT_ONCE);
  const damages = hostiles.map(() => everybody.map((): Damage[] => []));
  const hostile = Array.from({ length: short ? 1 : TIMES }, (_, time) =>
    hostiles.flatMap((each, a) =>
      everybody.map((side, s) => async () => {
        say(`time ${time + 1}, ${each.title}: ${side.name}`);
        const damage = await named(each.title, side, attack(tools, side, each, busy));
        if (side === NOTHING && !reached(each, damage)) {
          throw new Error(
            `Without protection the program "${each.title}" did not do what its line says, so the line would prove nothing. ` +
              `Is the machine short of memory? What was seen: ${JSON.stringify(damage)}`,
          );
        }
        damages[a]![s]!.push(damage);
      }),
    ),
  ).flat();
  await inTurn(hostile, SERVICES_AT_ONCE);
  emptyTemporary();
  const attacks = hostiles.map(({ title }, a) => {
    const [alone, ...damage] = damages[a] as [Damage[], ...Damage[][]];
    return { title, alone, damage };
  });

  return {
    format: 2,
    hint: true,
    at: new Date().toISOString(),
    commit,
    part,
    machine: `${cpus()[0]?.model}, ${cpus().length} processors, Linux ${release()}`,
    node: execFileSync(tools.node, ["-p", "`Node ${process.version} with V8 ${process.versions.v8}`"], { encoding: "utf8" }).trim(),
    starts,
    sides: sides.map(({ name, version, call, docs, environment, readyBytes, warning }) => ({
      name,
      version,
      call,
      docs,
      ...(part !== "protection" && { environment, readyBytes }),
      warning,
    })),
    speed: all.map(({ title, figures }, m) => ({ title, figures, cells: cells[m]! })),
    places,
    attacks,
  };
}

const [command, file, ...rest] = process.argv.slice(2);
if (command === undefined) await measure();
else if ((command === "cost" || command === "large" || command === "protection") && file === undefined) await measure(command);
else if (command === "check") await check(process.argv.slice(3));
else if (command === "own" && file === undefined) await own();
else if (command === "show" && file !== undefined && rest.length === 0) {
  const report = JSON.parse(readFileSync(file, "utf8")) as Report;
  if (report.format !== 2) throw new Error(`${file} was written by another version of this harness. Its tables are in the .md beside it.`);
  console.log(show(report));
} else {
  console.error(USAGE);
  process.exitCode = 2;
}
