/** What our documents and messages point to in our documents is there. */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path/posix";
import { test } from "node:test";
import { REPOSITORY } from "../src/version.ts";

// `prototype/` stays as it was.
const files = execFileSync("git", ["ls-files", "-z", "*.md", "*.ts", "*.rs", "*.sb", ":!prototype"], { cwd: REPOSITORY, encoding: "utf8" })
  .split("\0")
  .filter((file) => file !== "");
const read = (file: string) => readFileSync(join(REPOSITORY, file), "utf8");
const withoutCode = (text: string) => text.replace(/^( *)```[^]*?^\1```$/gm, "");
/** As GitHub makes the name of a heading's place. */
const place = (heading: string) =>
  heading
    .replace(/\[([^\]]*)\]\([^)]*\)/g, "$1")
    .toLowerCase()
    .replace(/[^\p{L}\p{N}_\- ]/gu, "")
    .replaceAll(" ", "-");

function headings(text: string): string[] {
  return [...withoutCode(text).matchAll(/^#+ (.+)$/gm)].map((match) => match[1]!);
}

/** A second heading with the same words gets `-1`, the third `-2`. */
function places(text: string): Set<string> {
  const all = new Set<string>();
  for (const name of headings(text).map(place)) {
    let free = name;
    for (let i = 1; all.has(free); i++) free = `${name}-${i}`;
    all.add(free);
  }
  return all;
}

/** The links of a document that lead nowhere. `textOf` has the text of a file, or nothing if there is none. */
function lost(document: string, text: string, textOf: (file: string) => string | undefined): string[] {
  const links = withoutCode(text).matchAll(/(?:\]\(|^ {0,3}\[[^\]\n]+\]:[ \t]+)(?![a-z]+:)([^)#\s]*)(?:#([^)\s]*))?/gm);
  return [...links].flatMap(([, path = "", at]) => {
    const file = path === "" ? document : join(dirname(document), path);
    const target = textOf(file);
    const isThere = target !== undefined && (at === undefined || !file.endsWith(".md") || places(target).has(at));
    return isThere ? [] : [`${document}: ${path}${at === undefined ? "" : `#${at}`}`];
  });
}

test("a link to a file or a heading that is not there is found", () => {
  const all: Readonly<Record<string, string>> = { "docs/a.md": "# A `b`, c?\n## Same\n## Same\n```sh\n# no heading\n```\n", "x.ts": "" };
  const of = (text: string) => lost("docs/b.md", `# Here\n${text}`, (file) => (file === "docs/b.md" ? `# Here\n${text}` : all[file]));
  assert.deepEqual(of("[a](a.md) [a](a.md#a-b-c) [a](a.md#same-1) [a](#here) [a](../x.ts) [a](https://v8.dev#x)\n```\n[a](gone.md)\n```\n"), []);
  for (const link of ["gone.md", "a.md#gone", "a.md#same-2", "a.md#no-heading", "#gone"]) assert.deepEqual(of(`[a](${link})`), [`docs/b.md: ${link}`]);
  assert.deepEqual(of("[a]: a.md#gone\n"), ["docs/b.md: a.md#gone"]);
});

test("each link in our documents leads to a file and a heading that are there", () => {
  const textOf = (file: string) => {
    if (!existsSync(join(REPOSITORY, file))) return undefined;
    return file.endsWith(".md") ? read(file) : "";
  };
  assert.deepEqual(files.filter((file) => file.endsWith(".md")).flatMap((file) => lost(file, read(file), textOf)), []);
});

test("each heading of a document that a message or a comment names is there, or a paragraph that begins with it", () => {
  const wrong: string[] = [];
  let count = 0;
  for (const file of files) {
    for (const [, document, heading] of read(file).matchAll(/(docs\/[\w-]+\.md)`?, \\?"([^"\\\n]+)\\?"/g)) {
      count += 1;
      const text = existsSync(join(REPOSITORY, document!)) ? read(document!) : "";
      const isThere = headings(text).includes(heading!) || text.includes(`**${heading}.**`);
      if (!isThere) wrong.push(`${file}: ${document}, "${heading}"`);
    }
  }
  assert.deepEqual(wrong, []);
  assert.ok(count > 20);
});
