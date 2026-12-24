# The npm packages

For people who build them. What a user has to know is in the [README](../README.md#install).

| Package | What is in it | Packed | Installed |
|---|---|---|---|
| `isotape` | the client, JavaScript and types; no dependencies but the two below | 0.1 MB | 0.3 MB |
| `@isotape/linux-x64-gnu` | the worker for Linux | 19 MB | 52 MB |
| `@isotape/darwin-arm64` | the worker for macOS | 17 MB | 45 MB |

The two are optional dependencies of the first, in exactly its version. A package manager installs the one whose `os`,
`cpu` and `libc` fit. No package has an install script, and nothing is downloaded later. When isotape is first used,
`binary.ts` looks for the worker and refuses, by name, a system without one (`ISOTAPE_UNSUPPORTED_PLATFORM`) and a
package that is missing, of another version, or may not be executed (`ISOTAPE_BROKEN_INSTALL`).

`packages/packaging` makes them. Nothing in it can publish.

```sh
export RUSTY_V8_ARCHIVE_SHA256=…  # from .github/workflows/ci.yml, the one for your system
packages/packaging/linux/build.sh # or macos/build.sh, on a Mac
node packages/packaging/src/pack.ts --worker linux-x64=target/package/linux-x64/isotape-worker \
  --worker darwin-arm64=…         # on Linux any file will do, to try the rest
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

One question is open on Linux 4.18: a program that filled its memory was once `lost` there and did not reach its limit, for a
reason the log did not have ([#100](https://github.com/rifty-labs/isotape/issues/100)).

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
| `refuses` | the same, optional packages left out, or node_modules or yarn's settings made for a Mac | the error names the package, and its command mends it |
| `musl` | Alpine with `gcompat` | the error names glibc |
| `old-glibc`, `new-glibc` | see above | runs |
| `old-kernel` | see above. Needs `/dev/kvm` | runs |
| `hardened` | no capabilities, no new privileges, read-only files | runs |
| `no-seccomp` | a container that forbids `seccomp` | `ISOTAPE_SANDBOX_UNAVAILABLE` names it |

CI also installs them without a container on macOS, where they run, and on Windows and Linux on arm64, where the error
names the system. With Node for Intel on a Mac with Apple silicon, it says to install the other one.

## Crash reports

The packages have no symbols. Those of each build are an artifact of it, `symbols-linux-x64` and `symbols-darwin-arm64`.
A worker and its symbols belong together by the build id: `readelf --notes isotape-worker`, `dwarfdump --uuid` on macOS.
With `isotape-worker.debug` beside the worker, `gdb` and `addr2line -e isotape-worker.debug` name functions and lines.
