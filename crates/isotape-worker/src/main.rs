//! For now a command for development: it runs programs and prints what came of them. The
//! protocol the Node client speaks comes later.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::time::Duration;

use isotape_core::{Limits, Outcome, Program, Report, Snapshot, Worker};
use serde_json::{Value, json};

const USAGE: &str = "\
Runs JavaScript in V8 isolates and prints one line of JSON per program.

usage: isotape-worker run [options] [file...]
       isotape-worker --version

Without a file the program is read from stdin. Several files run one after another on the
same worker, each in a fresh isolate.

options:
  --heap-mib N          JavaScript heap
  --array-buffer-mib N  contents of ArrayBuffers
  --wall-ms N           time per program
  --output-bytes N      what isotape.write keeps
  --result-bytes N      result as JSON text
  --timers N            timers waiting at the same time
  --snapshot FILE       run this trusted source once and start every program from its state";

fn main() -> ExitCode {
    let mut args: VecDeque<String> = std::env::args().skip(1).collect();
    let done = match args.pop_front().as_deref() {
        Some("run") => run(args),
        Some("--version") if args.is_empty() => {
            println!(
                "isotape-worker {} (V8 {})",
                env!("CARGO_PKG_VERSION"),
                isotape_core::v8_version()
            );
            Ok(())
        }
        Some("--help") => {
            println!("{USAGE}");
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("isotape-worker: {message}");
            ExitCode::from(2)
        }
    }
}

fn run(mut args: VecDeque<String>) -> Result<(), String> {
    const MIB: usize = 1024 * 1024;
    let mut limits = Limits::default();
    let mut snapshot = None;
    let mut files = Vec::new();
    while let Some(arg) = args.pop_front() {
        if !arg.starts_with("--") {
            files.push(arg);
            continue;
        }
        let value = args
            .pop_front()
            .ok_or_else(|| format!("{arg} needs a value"))?;
        if arg == "--snapshot" {
            let built = Snapshot::build(&read(&value)?).map_err(|error| error.to_string())?;
            snapshot = Some(built);
            continue;
        }
        let number: usize = value
            .parse()
            .map_err(|_| format!("{arg} needs a whole number, not {value:?}"))?;
        match arg.as_str() {
            "--heap-mib" => limits.heap_bytes = number.saturating_mul(MIB),
            "--array-buffer-mib" => limits.array_buffer_bytes = number.saturating_mul(MIB),
            "--wall-ms" => limits.wall_time = Duration::from_millis(number as u64),
            "--output-bytes" => limits.output_bytes = number,
            "--result-bytes" => limits.result_bytes = number,
            "--timers" => limits.timers = number,
            _ => return Err(format!("there is no option {arg}; see --help")),
        }
    }

    let sources = if files.is_empty() {
        let mut source = String::new();
        io::stdin()
            .read_to_string(&mut source)
            .map_err(|error| format!("cannot read the program from stdin: {error}"))?;
        vec![source]
    } else {
        files
            .iter()
            .map(|file| read(file))
            .collect::<Result<_, _>>()?
    };

    let mut worker = Worker::new();
    for source in sources {
        let mut program = Program::new(source).limits(limits.clone());
        if let Some(snapshot) = &snapshot {
            program = program.snapshot(snapshot);
        }
        let report = worker.run(&program).map_err(|error| error.to_string())?;
        writeln!(io::stdout(), "{}", to_json(&report))
            .map_err(|error| format!("cannot write the outcome: {error}"))?;
    }
    Ok(())
}

fn read(file: &str) -> Result<String, String> {
    fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))
}

fn to_json(report: &Report) -> Value {
    let mut line = match &report.outcome {
        // As text: the program made it, so it stays apart from what we say.
        Outcome::Value(json) => json!({ "outcome": "value", "json": json }),
        Outcome::Error(error) => json!({
            "outcome": "error",
            "kind": error.kind.name(),
            "message": error.message,
            "stack": error.stack,
        }),
        Outcome::Limit(limit) => json!({ "outcome": "limit", "limit": limit.name() }),
    };
    line["stdout"] = String::from_utf8_lossy(&report.output.stdout).into();
    line["stderr"] = String::from_utf8_lossy(&report.output.stderr).into();
    line["truncated"] = report.output.truncated.into();
    line["leaked"] = report.leaked.into();
    line
}
