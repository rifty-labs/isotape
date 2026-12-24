/** What isotape and others cost, and what each protects from. See README.md. */
import { execFileSync } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { cpus, release } from "node:os";
import { join } from "node:path";
import { attack, type Cell, type Damage, measures, place, type Place, reached } from "./driver.ts";
import { show } from "./report.ts";
import { HERE, ROOT, setUp } from "./setup.ts";
import { NOTHING, type Side, sides as sidesOf } from "./sides.ts";
import { ATTACKS, SPEEDS } from "./work.ts";

const USAGE = `What isotape and others cost, and what each protects from. See bench/compare/README.md.

usage: node bench/compare/compare.ts             measure everything and write a result
       node bench/compare/compare.ts check       run everything once and check the results, no figures
       node bench/compare/compare.ts show FILE   print a result again`;

/** A result, as it is in the file. */
export interface Report {
  readonly format: 1;
  /** Not taken on a quiet machine. Every place that shows a figure says so. */
  readonly hint: true;
  readonly at: string;
  readonly commit: string;
  readonly machine: string;
  readonly node: string;
  readonly starts: number;
  readonly sides: readonly { readonly name: string; readonly version: string }[];
  readonly speed: readonly {
    readonly title: string;
    readonly figures: Readonly<Record<string, string>>;
    /** For each side, one cell for each start. */
    readonly cells: readonly (readonly Cell[])[];
  }[];
  readonly places: readonly Place[];
  readonly attacks: readonly {
    readonly title: string;
    /** Without any protection. */
    readonly alone: Damage;
    /** For each side but bare V8. */
    readonly damage: readonly Damage[];
  }[];
}

/** Each side starts so many services for each thing that is measured. */
const STARTS = 6;

const git = (...args: string[]) => execFileSync("git", args, { cwd: ROOT, encoding: "utf8" }).trim();

/** What is here, if it is a commit and nothing else. */
function cleanCommit(): string {
  if (git("status", "--porcelain", "--untracked-files=normal", "--", ".", ":!bench/compare/results") !== "") {
    throw new Error("There are local changes, and a result has to name its commit. Commit them and start again.");
  }
  return git("rev-parse", "HEAD");
}

async function measure(): Promise<void> {
  const commit = cleanCommit();
  const report = await run(STARTS, (line) => console.error(line));
  // Every service reads its files anew.
  if (cleanCommit() !== commit) throw new Error("The commit changed while it was measured. Leave the folder alone and start again.");
  const name = `${report.at.replace(/[-:]/g, "").slice(0, 15)}Z-linux-x64-${report.commit}`;
  mkdirSync(join(HERE, "results"), { recursive: true });
  const file = join(HERE, "results", name);
  writeFileSync(`${file}.json`, `${JSON.stringify(report, null, 1)}\n`);
  writeFileSync(`${file}.md`, show(report));
  console.log(show(report));
}

/** The same with two runs each. A wrong result ends it. Says nothing about time. */
async function check(): Promise<void> {
  const report = await run(1, (line) => console.error(line));
  console.log("\nThe program runs in");
  for (const [i, { process, filtered }] of report.places.entries()) {
    console.log(`  ${report.sides[i + 1]!.name}: ${process}, ${filtered ? "with a" : "no"} filter on system calls`);
  }
  for (const { title, alone, damage } of report.attacks) {
    console.log(`\n${title}`);
    for (const [i, each] of [alone, ...damage].entries()) {
      const name = i === 0 ? NOTHING.name : report.sides[i]!.name;
      console.log(`  ${name}: ${each.gotOut ? "GOT OUT, " : ""}${each.program} | neighbour ${each.neighbour} | service ${each.service} | next ${each.next}`);
    }
  }
  console.log("\nEverything ran, and every result of the first table was right.");
  console.log("What the hostile programs did stands above. Nobody has judged it but you.");
}

/** So many services at once in a check, which looks at no time. When times are taken there is one. */
const CHECKED_AT_ONCE = 4;
/** What hostile programs do is no time either, but a machine that is too busy could look like a service that stands still. */
const ATTACKED_AT_ONCE = 2;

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

async function run(starts: number, say: (line: string) => void): Promise<Report> {
  const short = starts === 1;
  const tools = await setUp(!short);
  const commit = git("rev-parse", "--short", "HEAD");
  const sides = sidesOf(commit);
  const all = measures(SPEEDS);
  const atOnce = short ? CHECKED_AT_ONCE : 1;

  const cells = all.map(() => sides.map((): Cell[] => []));
  const takes: (() => Promise<void>)[] = [];
  for (let start = 0; start < starts; start++) {
    for (const [m, measure] of all.entries()) {
      // Another one goes first each time.
      for (let turn = 0; turn < sides.length; turn++) {
        const s = (start + turn) % sides.length;
        takes.push(async () => {
          say(`start ${start + 1} of ${starts}, ${sides[s]!.name}: ${measure.title}`);
          cells[m]![s]!.push(await named(measure.title, sides[s]!, measure.take(tools, sides[s]!, short)));
        });
      }
    }
  }
  await inTurn(takes, atOnce);

  const candidates = sides.filter((side) => side.candidate !== undefined);
  const places = await inTurn(candidates.map((side) => () => named("where programs run", side, place(tools, side))), atOnce);
  const everybody = [NOTHING, ...candidates];
  const hostile = ATTACKS.flatMap((each) =>
    everybody.map((side) => async () => {
      say(`${each.title}: ${side.name}`);
      const damage = await named(each.title, side, attack(tools, side, each));
      if (side === NOTHING && !reached(each, damage)) {
        throw new Error(
          `Without protection the program "${each.title}" did not do what its line says, so the line would prove nothing. ` +
            `Is the machine short of memory? What was seen: ${JSON.stringify(damage)}`,
        );
      }
      return damage;
    }),
  );
  const damages = await inTurn(hostile, short ? CHECKED_AT_ONCE : ATTACKED_AT_ONCE);
  const attacks = ATTACKS.map((each, a) => {
    const [alone, ...damage] = damages.slice(a * everybody.length, (a + 1) * everybody.length) as [Damage, ...Damage[]];
    return { title: each.title, alone, damage };
  });

  return {
    format: 1,
    hint: true,
    at: new Date().toISOString(),
    commit,
    machine: `${cpus()[0]?.model}, ${cpus().length} processors, Linux ${release()}`,
    node: execFileSync(tools.node, ["-p", "`Node ${process.version} with V8 ${process.versions.v8}`"], { encoding: "utf8" }).trim(),
    starts,
    sides: sides.map(({ name, version }) => ({ name, version })),
    speed: all.map(({ title, figures }, m) => ({ title, figures, cells: cells[m]! })),
    places,
    attacks,
  };
}

const [command, file, ...rest] = process.argv.slice(2);
if (command === undefined) await measure();
else if (command === "check" && file === undefined) await check();
else if (command === "show" && file !== undefined && rest.length === 0) {
  console.log(show(JSON.parse(readFileSync(file, "utf8")) as Report));
} else {
  console.error(USAGE);
  process.exitCode = 2;
}
