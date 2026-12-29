//! The process programs run in. The service starts it and speaks the protocol of
//! `docs/protocol.md` with it over two pipes.

mod calls;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod check;
mod end;
mod outbox;
mod serve;
mod starter;
mod turns;

use std::process::ExitCode;

use serve::Task;

const USAGE: &str = "\
Runs JavaScript for the npm package `isotape`, which starts this program by itself.

usage: isotape-worker serve [--ahead | --shared-process] [--same-turn] [--file] [--rules]
       isotape-worker start <program> <runs> --groups <keepForServiceMiB>
       isotape-worker start <program> <runs> [<MiB> [<file> [<checker>]]]
       isotape-worker check [--rules | <act>]
       isotape-worker --version
       isotape-worker --v8

`serve` reads the protocol of docs/protocol.md from descriptor 0 and writes it to
descriptor 1. When it has to end, one line on descriptor 2 says why. With --ahead it is
started before anybody needs it, and does at once what else the first program would wait for.
With --shared-process it runs programs of several tenants: their clocks go in steps of 0.1 ms, and
none waits for one that does not stop. On Linux programs have their turn on a processor after
the service, but not with --same-turn. With --file descriptor 3 is a file in memory, open for
reading only, by which long bytes come: see docs/protocol.md, \"The file\".
`start` starts <program> with `serve` whenever the service asks for a worker, and tells it when
one ends. See docs/protocol.md, \"The starter\". It ends a worker that has more threads than one with
so many <runs> at a time can need, or more than half of the machine's memory while the system is short of it.
With --groups it limits workers together to leave <keepForServiceMiB> MiB for the service
and gives each a memory group of its own, or says why it cannot. Tests
give other <MiB>, a <file> with the system's level, and another program for `check`.
`check` is only there on macOS. The starter runs it once: it says whether the system ends a process that does what the
sandbox forbids. For that it starts itself again, once for each <act>.
--rules is only there on macOS too: the starter makes the rules of the sandbox once, and sends them first on descriptor 0.
Without it `serve` and `check` make them. An <act> always gets them there.
`--v8` says as JSON which V8 it is linked with, and how it starts it. The bench asks that.";

fn v8() -> String {
    isotape_core::start_v8(|why| {
        eprintln!("isotape: {why}");
        std::process::abort()
    });
    let v8 = isotape_core::v8_identity();
    // Neither flags nor a version have anything in them that JSON writes in another way.
    format!(
        r#"{{"version":{:?},"flags":{:?},"cache_tag":{},"heap_ceiling_bytes":{}}}"#,
        v8.version,
        isotape_core::V8_FLAGS,
        v8.cache_tag,
        v8.heap_ceiling_bytes
    )
}

fn main() -> ExitCode {
    #[cfg(feature = "uncounted-for-bench")]
    isotape_core::allow_uncounted_malloc();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve", ref options @ ..] if let Some(task) = Task::read(options) => serve::serve(task),
        ["start", program, runs, "--groups", ref args @ ..] => {
            let [mib] = args else {
                end::end("--groups needs keepForServiceMiB");
            };
            let Ok(reserve) = mib.parse::<std::num::NonZeroU32>() else {
                end::end("keepForServiceMiB must be a whole number from 1 to 4294967295");
            };
            starter::start(program.into(), runs, Some(reserve.get()), &[])
        }
        ["start", program, runs, ref for_tests @ ..] if for_tests.len() <= 3 => {
            starter::start(program.into(), runs, None, for_tests)
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ["check"] => check::check(false),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ["check", "--rules"] => check::check(true),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        ["check", act] if let Some(act) = isotape_sandbox::Act::named(act) => check::try_act(act),
        ["--version"] => println!(
            "isotape-worker {} (V8 {})",
            env!("CARGO_PKG_VERSION"),
            isotape_core::v8_version()
        ),
        ["--v8"] => println!("{}", v8()),
        ["--help"] => println!("{USAGE}"),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
