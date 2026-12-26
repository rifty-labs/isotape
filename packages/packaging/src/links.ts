// The links in the documents of the main package.
import { existsSync } from "node:fs";
import { dirname, join, normalize } from "node:path/posix";
import { REPOSITORY } from "./version.ts";

/** Those of the main package. */
export const DOCUMENTS = ["README.md", "LICENSE", "docs/api.md", "docs/memory.md", "docs/neighbours.md"];

/** The text of a document, whose links to files that are not in the package lead to GitHub instead of nowhere. */
export function withLinksOutside(text: string, document: string, packed: readonly string[]): string {
  // `[a](path#place "title")`, and `[b]: path#place "title"`, which `[a][b]` stands for.
  const links = /(\]\(|^ {0,3}\[[^\]\n]+\]:[ \t]+)(?![a-z]+:|#)([^)#\s]+)(#[^)\s]*)?(?=[ \t]*(?:\)|["'(]|$))/gm;
  return text.replace(links, (link, start: string, path: string, place = "") => {
    // From the top of the repository. Nothing in a package is found that way.
    const isFromTheTop = path.startsWith("/");
    const file = isFromTheTop ? normalize(path.slice(1)) : join(dirname(document), path);
    if (packed.includes(file) && !isFromTheTop) return link;
    if (!existsSync(join(REPOSITORY, file))) throw new Error(`${document} has a link to ${file}, and there is no such file`);
    return `${start}https://github.com/rifty-labs/isotape/blob/main/${file}${place}`;
  });
}
