import type { Report } from "./compare.ts";
import { type Cell, type Damage, median } from "./driver.ts";

const HINT = "hint";

const number = (value: number) =>
  value >= 100 ? value.toFixed(0) : value >= 10 ? value.toFixed(1) : value >= 0.1 ? value.toFixed(2) : value.toFixed(3);

const row = (cells: readonly string[]) => `| ${cells.join(" | ")} |`;
const table = (head: readonly string[], rows: readonly (readonly string[])[]) =>
  [row(head), row(head.map(() => "---")), ...rows.map(row)].join("\n");

/** What the figures of a line are called for a reader. */
const LINES: Readonly<Record<string, string>> = {
  time: "time",
  busy: "event loop at work, for each program",
  stop: "longest stop of the event loop",
  rate: "rate",
  p99: "99 of 100 are done within",
};

/** The middle one of all starts, and the least and the most. */
function middle(cells: readonly Cell[], figure: string): string {
  const none = cells.find((cell) => "none" in cell);
  if (none) return none.none as string;
  const values = cells.map((cell) => (cell as Record<string, number>)[figure]).filter((value) => value !== undefined);
  if (values.length === 0) return "–";
  return `${number(median(values))} (${number(Math.min(...values))}–${number(Math.max(...values))}) ${HINT}`;
}

function damage({ program, gotOut, neighbour, service, next, grownMib }: Damage): string {
  const said = program.replace(/no way out: .*/, "no way out").replaceAll("|", "\\|").replaceAll("\n", " ");
  return [
    gotOut ? `**got out**: ${said}` : said,
    `neighbour: ${neighbour}`,
    `service: ${service}`,
    `next program: ${next}`,
    `grew by ${Math.round(grownMib)} MiB, ${HINT}`,
  ].join("<br>");
}

/** The two tables, in Markdown. */
export function show(report: Report): string {
  const { sides, speed, places, attacks } = report;
  const candidates = sides.slice(1);
  const speeds = speed.flatMap(({ title, figures, cells }) =>
    Object.entries(figures).map(([figure, unit]) => [
      `${title}: ${LINES[figure] ?? figure}, ${unit}`,
      ...cells.map((each) => middle(each, figure)),
    ]),
  );
  return `# isotape and others, ${report.at.slice(0, 10)}

**Every figure here is a ${HINT}, not a measurement to quote**: it was not taken on a quiet machine. The second table
shows one run of each hostile program. Where an outcome is known to differ from run to run, the README says so.

Commit ${report.commit}, ${report.node}, ${report.machine}. Versions: ${sides.map(({ name, version }) => `${name} ${version}`).join("; ")}.

## What it costs

The middle of ${report.starts} starts, and in brackets the least and the most.

${table([`${HINT}s`, ...sides.map(({ name }) => name)], speeds)}

## What it protects from

${table(
  ["", "no protection", ...candidates.map(({ name }) => name)],
  [
    [
      "The program runs in",
      "the service's process",
      ...places.map(({ process, filtered }) => `${process}${filtered ? ", with a filter on system calls" : ""}`),
    ],
    ...attacks.map(({ title, alone, damage: each }) => [title, damage(alone), ...each.map(damage)]),
  ],
)}
`;
}
