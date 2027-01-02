# The npm packages and their release

For people who build them. What a user has to know is in the [README](../README.md#install).

| Package | What is in it | Packed | Installed |
|---|---|---|---|
| `isotape` | the client, JavaScript and types; no dependencies but the two below | 0.2 MB | 0.8 MB |
| `@isotape/linux-x64-gnu` | the worker for Linux | 19 MB | 55 MB |
| `@isotape/darwin-arm64` | the worker for macOS | 17 MB | 48 MB |

The two are optional dependencies of the first, in exactly its version. A package manager installs the one whose `os`,
`cpu` and `libc` fit. No package has an install script, and nothing is downloaded later. When isotape is first used,
`binary.ts` looks for the worker and refuses, by name, a system without one (`ISOTAPE_UNSUPPORTED_PLATFORM`) and a
package that is missing, of another version, or may not be executed (`ISOTAPE_BROKEN_INSTALL`).

The first has the README and `docs/` that a user needs. A link from them to a file that is not in the package leads
to that file in the commit the package is made from, so that it fits the version one has. In the README all links to files
do, because npmjs.com shows it and would lead to the newest file. The logo comes from that same commit.
Only `SECURITY.md` is always the newest.
`release-files.ts` fails on a link to any other place in the files of this repository.

`packages/packaging` makes them, and publishes nothing.

```sh
export RUSTY_V8_ARCHIVE_SHA256=…  # `v8` in .github/workflows/packaging.yml, for your system
pnpm install --frozen-lockfile
packages/packaging/linux/build.sh # on Linux, and packages/packaging/macos/build.sh on a Mac
# Copy the Mac worker to the same path on Linux, then pack both there.
node packages/packaging/src/pack.ts --worker linux-x64=target/package/linux-x64/isotape-worker \
  --worker darwin-arm64=target/package/darwin-arm64/isotape-worker
packages/packaging/clean/run.sh
```

## The oldest system

| | Oldest | Why not older | Tried |
|---|---|---|---|
| glibc | 2.28 | the worker is linked against it | on AlmaLinux 8, and on Fedora 44 with 2.43 |
| Linux | 4.18 | nobody has tried | in a virtual machine with the first kernel of RHEL 8, 4.18.0-80 |
| macOS | 15.8 | the kernel of 15.0 to 15.3 lacks routines the sandbox names; nobody has tried 15.4 to 15.7 | in CI on macOS 15 |
| Node | 24.14.1, 25.8.2 | the holes named in the [README](../README.md#install) | in CI on 24.14.1 |

glibc and Linux are what the Node project asks for its own builds of Node 24. Node 22 has the holes closed since 22.22.2,
but its support ends in April 2027, so it is left out.

The oldest glibc cannot rise by accident: the build runs in an image with 2.28, named by its digest, and
`check-worker.ts` reads from the finished worker which version each symbol needs. It fails with the name of the symbol. The
usual reason is a function that is newer than 2.28, such as `gettid` of glibc 2.30; the system call behind it is there.

## Machines like those of users

`clean/run.sh` installs the tarballs in containers without a compiler, without the workspace and without a network. A small
registry inside the container has the packages and nothing else, so whatever else is asked for is an error. It runs the
first example of the packed README and a few hostile programs.

| Row | Machine | Expected |
|---|---|---|
| `installs` | Debian 12: npm, npm with `--ignore-scripts`, pnpm, yarn 1, yarn 4 with node_modules and with Plug'n'Play | runs |
| `refuses` | the same, optional packages left out, the worker's file gone, or node_modules or yarn's settings made for a Mac | the error names the package, and what it says mends it |
| `musl` | Alpine with `gcompat` | the error names glibc |
| `old-glibc`, `new-glibc` | see above | runs |
| `old-kernel` | see above. Needs `/dev/kvm` | runs |
| `old-node` | Debian 12 with Node 16, 20 and 22 | the error names the version and the ones that work |
| `hardened` | no capabilities, no new privileges, read-only files | runs |
| `no-seccomp` | a container that forbids `seccomp` | `ISOTAPE_SANDBOX_UNAVAILABLE` names it |

CI also installs them without a container on macOS, where they run, and on Windows and Linux on arm64, where the error
names the system. With Node for Intel on a Mac with Apple silicon, it says to install the other one.

## Versions

The version stands in one place: `[workspace.package]` in `Cargo.toml`. The worker is built with it, and `pack.ts` writes
it into all packages. `check-worker.ts` refuses a worker that says another one, on the system where it was built. It
also refuses one whose V8 has another number than the list of what is in the worker. `pack.ts` asks for the version again,
but only the worker for the system it runs on: it believes any other file you give it.

A client and a worker of two releases do not fit. Three things keep them apart:

1. The main package asks for the platform packages in exactly its own version.
2. If another one got there all the same, by `overrides` or a copied `node_modules`, `new Isotape()` compares the two and
   throws `ISOTAPE_BROKEN_INSTALL` with both versions.
3. The first message of each side has the version of the protocol, and either side ends the connection over another one
   (`wrong-version` in [protocol.md](protocol.md)). A run is then refused with `ISOTAPE_WORKER_START_FAILED`. A change of a
   message needs a new number there.

What none of them sees: a file `isotape-worker` that somebody replaced by hand, with the same protocol.

## Licences

Each platform package has two files: `THIRD-PARTY-NOTICES.txt`, with V8, its libraries and every crate in the worker, and
`rust-standard-library.html`, which comes with the compiler. The crates bring their own texts. Those of V8 and its
libraries are missing in the `v8` crate, so they are in `packages/packaging/notices`; packing fails if they are about
another version, or if V8 has a library that is not named.

V8 and its libraries also have notices in the middle of their files, for code of others or for one file. Packing takes
them from the sources: V8's from the release that our V8 is in, the others' from the crate. Some only link to their licence, as for Go's code in V8's BigInt. Those texts are
`by-hand__*.txt`, and **nothing fails if one is missing**: each new V8 needs a look ([v8-bump.md](v8-bump.md)).

The list of what is in each worker names our V8, by the same sources.

No package has a dependency that is not named here: `release-files.ts` fails if one gets any, or if a platform package
has other notices than these.

## A release

1. In a PR, the version in `Cargo.toml`, then both lock files:
   `cargo update --workspace` and `cargo update --workspace --manifest-path crates/isotape-protocol/fuzz/Cargo.toml`.
   Three numbers and nothing behind them: npm takes a preview such as `0.1.0-beta.1` only with a `--tag`, and the workflow
   gives none. A test refuses such a version.
2. After the merge, start the workflow `Release` on `main` by hand. It builds and tries the packages like any other
   change, writes a list of what is in each worker (`*.cdx.json`, CycloneDX), the order in which the packages go out
   (`ORDER`) and the checksums of all of it (`SHA256SUMS`), and lets npm say what it would publish. All of it is in the artifact `release`. **Here it ends today.**
3. The job `hand-in` gives the packages to npm with `npm stage publish`: they wait there, and nobody can install them.
4. A maintainer looks at them on npm and approves each with a second factor: **the two platform packages first**, then
   `isotape`. Yarn cannot install the main package while one of the others is missing.
5. Download the artifacts `release`, `symbols-linux-x64` and `symbols-darwin-arm64` of that run and keep them. GitHub
   deletes them after 90 days, and without the symbols nobody can read a crash report of this release.

If `hand-in` stops halfway, npm refuses to take the same version again from a second run. Reject on npm what it has handed
in, then start again: `npm stage list` shows the ids, and `npm stage reject <id>` takes one each.

### Switching on the last step

**Each step here is for the owner of the project to do, by hand,** but for the pull requests in steps 4 and 9. Steps 1 and 4 and
the protection of `main` in step 3 are done, nothing else, and no name is reserved. The order matters.

1. The repository is public. **Done.** For a private one npm writes
   [no provenance](https://docs.npmjs.com/trusted-publishers), the proof of which commit a package was built from.
   `hand-in` asks for it and stops if the repository is not public.
2. An account on npm with a second factor, and the organisation `isotape` there for the names `@isotape/…`. Do this early: if
   somebody else has that name, the two platform packages need another one, and that changes code.
3. In the settings of the repository:
   - `main` is protected. Even administrators need a pull request with passing `rust`, `rust-release`, `old-c-library`
     and `typescript` checks. Before a release, make sure all applicable checks pass on the commit you ship.
     GitHub does not let the only maintainer approve their own pull request. With two or more maintainers, require
     another maintainer's approval as well.
   - An environment `npm`, with a required reviewer, and only the branch `main` allowed. Switch off "Allow administrators to
     bypass configured protection rules", which is on at first. With two maintainers or more, also prevent
     self-review; a single one approves their own start.
4. `README.md` and `docs/api.md` no longer say that there is no package, because both are in it, and the version is the
   first one, `0.1.0`. **Done.**
5. The three names on npm. The workflow cannot do this: it needs a trusted publisher, and
   [the package has to exist](https://docs.npmjs.com/cli/v11/commands/npm-trust) before it can have one. So start `Release`
   on `main`, take the artifact `release`, and on your own machine, with npm 11.15 or newer, run
   `npm stage publish --access public ./<file>` for each file in `ORDER`. npm shows a public, empty version `0.0.0-stage` of
   each: **from here on the names are taken.** Do not approve what you handed in. It has no provenance.
6. On npm, for each of the three packages, a trusted publisher: this repository, the workflow `release.yml`, the
   environment `npm`, and the right to stage only. Go on at once: one that has published nothing within 2 days expires. npm
   does not say whether handing in counts as that, so approve the first version (step 9) within the 2 days too. One that
   has expired can be neither used nor changed: delete it in the settings of the package on npm and make a new one.

   The same as a command, for each package. It is from [npm's documentation](https://docs.npmjs.com/cli/v11/commands/npm-trust),
   and **nobody has tried it against npm yet**:

   ```sh
   npm trust github <package> --repo rifty-labs/isotape --file release.yml --env npm --allow-stage-publish
   ```
7. Reject the three versions from step 5, as above: `npm stage list`, then `npm stage reject <id>` for each. The same
   version can then be handed in again.
8. On npm, for each of the three packages, under "Publishing access": "Require two-factor authentication and disallow
   tokens". At first npm also takes a token that needs no second factor. The trusted publisher goes on working.
9. The variable `NPM_PUBLISH` of the repository, with the value `on`. Start `Release` once more: now `hand-in` gives the
   first version to npm, with provenance, and you approve it. Click each link of the README on npmjs.com once. Then a last
   pull request: the first paragraph of `SECURITY.md`
   says which version gets the fixes, in place of "There is no release of isotape yet", and here and in `release.yml` it no longer says
   that nothing is published, that no name is reserved and that `hand-in` is off. What is marked as not tried or not seen yet
   says what came of it: `npm trust` in step 6, and reading the environment in `hand-in`.

### Who could publish without that

| Who | What stops them |
|---|---|
| A pull request from a fork, also one that changes the workflows | GitHub lets its jobs only read; the environment `npm` takes `main` only and waits for a person; npm knows no workflow without that environment |
| Whoever can push a branch here | a workflow on it can ask for the right to write, so the protection of `main` has to hold it; then the same as above |
| Whoever can push to `main` | the person who approves, and the second factor on npm |
| An administrator of the repository, or their stolen account | **only the second factor on npm**: they can change each setting above, the reviewer too |
| Whoever has the npm account or a token of a maintainer | the second factor, and that npm takes no tokens: step 8 |
| A foreign action | each is named by its commit; the job that may talk to npm uses two of GitHub's own and checks out no code |
| Something planted in a cache | `packaging.yml` and `release.yml` use none |

There is no token of npm, neither in the repository nor in its secrets.

## Releases on GitHub

"Immutable releases" is on in the settings of the repository. **It holds for every release here, whatever it is for:** once
one is published, nobody can change, add or remove a file or move its tag, administrators included. Only the title, the
notes and the marks "pre-release" and "latest" can still be edited. So make a draft, add everything, look at it, and publish then. A release with a mistake can be
deleted, but [its tag cannot be used again](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases):
the next one needs another name. `gh release verify <tag>` says whether a release is such a one.

The ones called `v8-…` are not isotape. They have the V8 that we build for it: [v8-bump.md](v8-bump.md#our-own-build-of-v8).

## Crash reports

The packages have no symbols. Those of each build are an artifact of it, `symbols-linux-x64` and `symbols-darwin-arm64`.
A worker and its symbols belong together by the build id: `readelf --notes isotape-worker`, `dwarfdump --uuid` on macOS.
With `isotape-worker.debug` beside the worker, `gdb` and `addr2line -e isotape-worker.debug` name functions and lines.
