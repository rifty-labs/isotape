// The links in the documents of the main package.
import { existsSync } from "node:fs";
import { dirname, join } from "node:path/posix";
import { REPOSITORY } from "./version.ts";

/** Those of the main package. */
export const DOCUMENTS = ["README.md", "LICENSE", "docs/api.md"];

/** The text of a document, whose links to files that are not in the package lead to GitHub instead of nowhere. */
export function withLinksOutside(text: string, document: string, packed: readonly string[]): string {
  return text.replace(/\]\((?![a-z]+:|#)([^)#\s]+)(#[^)\s]*)?\)/g, (link, path: string, place = "") => {
    const file = join(dirname(document), path);
    if (packed.includes(file)) return link;
    if (!existsSync(join(REPOSITORY, file))) throw new Error(`${document} has a link to ${file}, and there is no such file`);
    return `](https://github.com/rifty-labs/isotape/blob/main/${file}${place})`;
  });
}
