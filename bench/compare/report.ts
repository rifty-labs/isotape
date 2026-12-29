import type { Report } from "./compare.ts";
import { type Cell, type Damage, median, type Place } from "./driver.ts";
import type { Part } from "./work.ts";

const HINT = "hint";

const number = (value: number) =>
  value === 0 ? "0" : value >= 100 ? value.toFixed(0) : value >= 10 ? value.toFixed(1) : value >= 0.1 ? value.toFixed(2) : value.toFixed(3);

const row = (cells: readonly string[]) => `| ${cells.join(" | ")} |`;
const table = (head: readonly string[], rows: readonly (readonly string[])[]) =>
  [row(head), row(head.map(() => "---")), ...rows.map(row)].join("\n");

/** What the figures are called for a reader. */
const FIGURES: Readonly<Record<string, string>> = {
  time: "time",
  busy: "event loop at work, for each program",
  mean: "the same on average",
  count: "programs that count",
  cold: "the first program after that, in a service that has run none",
  stop: "longest stop of the event loop",
  rate: "rate",
  p99: "99 of 100 are done within",
  once: "made once, before all programs",
  first: "until the result",
  up: "of it, until the service has its own code and begins with the candidate",
};

/** The middle one of all starts, and the least and the most. */
function middle(cells: readonly Cell[], figure: string, warning?: string): string {
  const nones = cells.flatMap((cell) => ("none" in cell ? [String(cell.none)] : []));
  if (nones.length > 0 && nones.length < cells.length) {
    const figures = cells.filter((cell) => !("none" in cell));
    return `${figures.length} of ${cells.length}: ${middle(figures, figure, warning)}<br>${nones.length} of ${cells.length}: ${counted(nones)}`;
  }
  if (nones.length > 0) return counted(nones);
  const values = cells.map((cell) => (cell as Record<string, number>)[figure]).filter((value) => value !== undefined);
  if (values.length === 0) return "–";
  const range = `${number(median(values))} (${number(Math.min(...values))}–${number(Math.max(...values))})`;
  return `${range} ${HINT}${warning ? `, ${warning}` : ""}`;
}

/** Each thing that was seen, the most frequent first, and how often if it was not always the same. */
function counted(all: readonly string[]): string {
  const counts = new Map<string, number>();
  for (const each of all) counts.set(each, (counts.get(each) ?? 0) + 1);
  if (counts.size === 1) return all[0]!;
  return [...counts]
    .sort(([, a], [, b]) => b - a)
    .map(([each, count]) => `${count} of ${all.length}: ${each}`)
    .join("<br>");
}

/** Without what differs in each run and says nothing: how long it took, how many bytes it was, an address. */
const steady = (text: string) =>
  text
    .replace(/no way out: .*/, "no way out")
    // V8 says in one of several ways where it was when the memory ran out.
    .replace(/(Fatal JavaScript out of memory): .*/, "$1")
    .replaceAll(/\b0x[0-9a-f]+\b/g, "0x…")
    .replaceAll(/\d+(?=ms\b| ms\b| bytes\b)/g, "…")
    .replaceAll(/\ballocated: \d+/g, "allocated: …")
    .replaceAll("|", "\\|")
    .replaceAll("\n", " ");

const damageRow = (name: string, place: string, all: readonly Damage[], warning?: string) => [
  name,
  place,
  counted(all.map(({ program, gotOut, unclear }) => `${gotOut ? "**got out**: " : unclear ? "**unclear**: " : ""}${steady(program)}`)),
  counted(all.map(({ neighbour }) => steady(neighbour))),
  counted(all.map(({ service }) => service)),
  counted(all.map(({ next }) => steady(next))),
  all.some(({ absent }) => absent) ? "–" : `${number(median(all.map(({ grownMib }) => grownMib)))} (${number(Math.min(...all.map(({ grownMib }) => grownMib)))}–${number(Math.max(...all.map(({ grownMib }) => grownMib)))}) ${HINT}${warning ? `, ${warning}` : ""}`,
];

const placeOf = ({ process, filtered, secluded }: Place) =>
  `${process}${filtered ? ", with a filter on system calls" : ""}${secluded ? `${filtered ? " and" : ", with"} namespaces of its own` : ""}`;

const ONLY: Readonly<Record<Part, string>> = {
  cost: "Only what each costs.",
  large: "Only what each costs with a large environment and large ready bytes.",
  protection: "Only what each protects from.",
};

/** In Markdown, the parts that were taken: a table for each thing that is measured, and one for each hostile program. */
export function show(report: Report): string {
  const { sides, speed, places, attacks } = report;
  const candidates = sides.slice(sides.length - places.length);
  const costs = speed.map(
    ({ title, figures, cells }) =>
      `### ${title}\n\n${table(
        [`${HINT}s`, ...Object.entries(figures).map(([figure, unit]) => `${FIGURES[figure] ?? figure}, ${unit}`)],
        cells.map((each, s) => [sides[s]!.name, ...Object.keys(figures).map((figure) => middle(each, figure, sides[s]!.warning))]),
      )}`,
  );
  const damages = attacks.map(
    ({ title, alone, damage }) =>
      `### ${title}\n\n${table(
        ["", "it runs in", "the program", "the neighbour's program", "the service", "the next program", "the process that grew most, MiB"],
        [
          damageRow("no protection", "the service's process", alone),
          ...damage.map((each, c) => damageRow(`${candidates[c]!.name}, ${candidates[c]!.version}`, placeOf(places[c]!), each, candidates[c]!.warning)),
        ],
      )}`,
  );
  const cost = `## What it costs

The middle of ${report.starts} starts, and in brackets the least and the most.

${costs.join("\n\n")}
`;
  const protection = `## What it protects from

Each hostile program ran ${attacks[0]?.alone.length} times with each. Where the outcome was not always the same, the table counts.

${damages.join("\n\n")}
`;
  // Results from before there was a part "large" do not name theirs.
  const part = report.part ?? (attacks.length === 0 ? "cost" : speed.length === 0 ? "protection" : undefined);
  const other = part === undefined ? "" : `**${ONLY[part]}** The other parts were not taken in this run.\n\n`;
  // Older results do not have it.
  const ways = sides.some(({ environment }) => environment !== undefined)
    ? `What stands for a prepared environment, and how bytes that the service has ready come to a program:

${table(
  ["", "a prepared environment", "ready bytes"],
  sides.map(({ name, environment, readyBytes }) => [name, environment ?? "", readyBytes ?? ""]),
)}

`
    : "";
  return `# isotape and others, ${report.at.slice(0, 10)}

${other}**Every figure here is a ${HINT}, not a measurement to quote**: it was not taken on a quiet machine. The README of
\`bench/compare\` says how each one is used, and what each line means.

Commit ${report.commit}, ${report.node}, ${report.machine}.

What each one is, the call that sets its limits, and the documentation it was used by:

${table(["", "version", "limits", "documentation"], sides.map(({ name, version, call, docs }) => [name, version, call, docs]))}

${ways}Node's documentation says: "The \`node:vm\` module is not a security mechanism. Do not use it to run untrusted code." And
its SECURITY.md: "Node.js trusts the code it is asked to run." Workers are such code. Both are here to show what they cost
and what they let through.

${[...(speed.length > 0 ? [cost] : []), ...(attacks.length > 0 ? [protection] : [])].join("\n")}`;
}
