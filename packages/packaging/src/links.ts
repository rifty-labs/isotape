// The links in the documents of the main package.
import { existsSync } from "node:fs";
import { dirname, join, normalize } from "node:path/posix";
import { REPOSITORY } from "./version.ts";

/** Those of the main package. */
export const DOCUMENTS = ["README.md", "LICENSE", "docs/api.md", "docs/memory.md", "docs/neighbours.md"];

const GITHUB = "https://github.com/rifty-labs/isotape/blob";
const logo = (ref: string) => `https://raw.githubusercontent.com/rifty-labs/isotape/${ref}/docs/isotape.png`;
/** Whoever has an old version still has to read how to report a hole today. */
const ALWAYS_NEWEST = ["SECURITY.md"];

/**
 * The text of a document, whose links to files that are not in the package lead to GitHub instead of nowhere: to the
 * files as they were in `commit`, from which the package is made. In the README every link to a file does: npmjs.com shows
 * it, and makes of a link to a file beside it one to the newest on GitHub.
 */
export function withLinksOutside(text: string, document: string, packed: readonly string[], commit: string): string {
  // The README uses HTML to size the image. GitHub's blob page would not render as an image.
  if (document === "README.md") text = text.replace(`<img src="${logo("main")}"`, `<img src="${logo(commit)}"`);
  // `[a](path#place "title")`, and `[b]: path#place "title"`, which `[a][b]` stands for.
  const links = /(\]\(|^ {0,3}\[[^\]\n]+\]:[ \t]+)(?![a-z]+:|#)([^)#\s]+)(#[^)\s]*)?(?=[ \t]*(?:\)|["'(]|$))/gm;
  return text.replace(links, (link, start: string, path: string, place = "") => {
    // From the top of the repository. Nothing in a package is found that way.
    const isFromTheTop = path.startsWith("/");
    const file = isFromTheTop ? normalize(path.slice(1)) : join(dirname(document), path);
    if (packed.includes(file) && !isFromTheTop && document !== "README.md") return link;
    if (!existsSync(join(REPOSITORY, file))) throw new Error(`${document} has a link to ${file}, and there is no such file`);
    return `${start}${GITHUB}/${ALWAYS_NEWEST.includes(file) ? "main" : commit}/${file}${place}`;
  });
}

/** The links of a packed document to files of this repository at another place than `commit`, such as `main`. */
export function linksToOtherCommits(text: string, commit: string): string[] {
  const links = text.match(/https?:\/\/[^/\s]+\/rifty-labs\/isotape\/[^)\s"'>]+/g) ?? [];
  // Only on github.com are these pages rather than names of refs.
  const page = /^https:\/\/github\.com\/rifty-labs\/isotape\/(?:issues|pull|releases|security)(?:[/?#]|$)/;
  const newest = ALWAYS_NEWEST.map((file) => `${GITHUB}/main/${file}`);
  return links.filter((link) =>
    !page.test(link) && link !== logo(commit) && !link.startsWith(`${GITHUB}/${commit}/`) && !newest.includes(link.replace(/#.*/, ""))
  );
}
