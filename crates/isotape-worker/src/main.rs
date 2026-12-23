use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args == ["--version"] {
        println!(
            "isotape-worker {} (V8 {})",
            env!("CARGO_PKG_VERSION"),
            isotape_core::v8_version()
        );
        return ExitCode::SUCCESS;
    }
    eprintln!("isotape-worker: the only supported call is `isotape-worker --version`");
    ExitCode::from(2)
}
