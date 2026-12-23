//! The process programs run in. The service starts it and speaks the protocol of
//! `docs/protocol.md` with it over two pipes.

mod end;
mod outbox;
mod serve;

use std::process::ExitCode;

const USAGE: &str = "\
Runs JavaScript for the npm package `isotape`, which starts this program by itself.

usage: isotape-worker serve [--shared-process]
       isotape-worker --version

`serve` reads the protocol of docs/protocol.md from descriptor 0 and writes it to
descriptor 1. When it has to end, one line on descriptor 2 says why. With --shared-process
it runs programs of several tenants, and their clocks go in steps of 0.1 ms.";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve"] => serve::serve(isotape_sandbox::lock_down, false),
        ["serve", "--shared-process"] => serve::serve(isotape_sandbox::lock_down, true),
        ["--version"] => println!(
            "isotape-worker {} (V8 {})",
            env!("CARGO_PKG_VERSION"),
            isotape_core::v8_version()
        ),
        ["--help"] => println!("{USAGE}"),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
