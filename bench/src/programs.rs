//! The programs that do the work: this one, for the engines in Rust, and isotape's worker.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const HARNESS: &str = env!("CARGO_PKG_NAME");
/// The part of isotape that a service starts. It has the same features as the harness.
const WORKER: &str = "isotape-worker";

/// Both, as cargo has just built them. There is no other way to get one: a program that lies about may
/// be of any age, and nothing in a result would show it.
///
/// Cargo goes by the times of files. It does not see a source that is dated before the last build, nor a
/// program that was overwritten in place. A measurement does not depend on that: see [`forget`].
pub struct Programs {
    harness: PathBuf,
    worker: PathBuf,
}

impl Programs {
    /// `cargo` has its environment and the directory to work in; `options` say which build it is.
    pub fn build(mut cargo: Command, options: &[&str]) -> Result<Self, String> {
        let output = cargo
            .args(["build", "--locked", "-p", HARNESS, "-p", WORKER])
            .args(options)
            // Cargo says where the programs are, also if there was nothing to do.
            .arg("--message-format=json-render-diagnostics")
            .stderr(Stdio::inherit())
            .output()
            .map_err(|error| format!("cannot start cargo: {error}"))?;
        if !output.status.success() {
            return Err(format!("cargo could not build {HARNESS} and {WORKER}"));
        }
        let messages = String::from_utf8_lossy(&output.stdout);
        let built = |name: &str| {
            let mut programs = messages.lines().filter_map(|line| {
                let message: serde_json::Value = serde_json::from_str(line).ok()?;
                Some(PathBuf::from(message["executable"].as_str()?))
            });
            let program = programs.find(|program| program.ends_with(name));
            program.ok_or(format!("cargo built no {name}"))
        };
        Ok(Self {
            harness: built(HARNESS)?,
            worker: built(WORKER)?,
        })
    }

    pub fn harness(&self) -> &Path {
        &self.harness
    }

    pub fn worker(&self) -> &Path {
        &self.worker
    }
}

/// Removes what cargo has built in release mode of every crate of the workspace and of `package`, so that
/// the next build cannot take any of it for new.
pub fn forget(mut cargo: Command, package: &str) -> Result<(), String> {
    let cleaned = cargo
        .args(["clean", "--locked", "--release", "--workspace"])
        .args(["-p", package])
        .stderr(Stdio::inherit())
        .status();
    if !cleaned.is_ok_and(|status| status.success()) {
        return Err(format!(
            "cargo cannot remove what it built before of isotape and {package}"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::SystemTime;

    use super::*;
    use crate::machine::{ask, command};
    use crate::tests::Scratch;

    /// Two small programs with the names of ours, built by the real cargo.
    #[test]
    fn an_old_program_is_never_taken() {
        let workspace = Scratch::new("programs");
        let write = |file: &str, text: &str| {
            let file = workspace.0.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        let mut lock = "version = 4\n".to_owned();
        for name in [HARNESS, WORKER] {
            let package = format!("name = \"{name}\"\nversion = \"0.0.0\"\n");
            write(
                &format!("{name}/Cargo.toml"),
                &format!("[package]\n{package}edition = \"2024\"\n"),
            );
            lock += &format!("\n[[package]]\n{package}");
        }
        let members =
            format!("[workspace]\nresolver = \"3\"\nmembers = [\"{HARNESS}\", \"{WORKER}\"]\n");
        write("Cargo.toml", &members);
        write("Cargo.lock", &lock);
        write(&format!("{HARNESS}/src/main.rs"), "fn main() {}");
        let cargo = || {
            let mut cargo = command(crate::cargo());
            cargo.current_dir(&workspace.0);
            // Not where the caller's own programs of these names are.
            cargo.env("CARGO_TARGET_DIR", workspace.0.join("target"));
            cargo
        };
        let source = format!("{WORKER}/src/main.rs");
        let build = |worker: &str| {
            write(&source, worker);
            Programs::build(cargo(), &["--release"])
        };
        let says = |programs: &Programs| ask(programs.worker().to_str().unwrap(), &[]).unwrap();

        let first = build("fn main() { println!(\"old\") }").unwrap();
        assert_eq!(says(&first), "old");
        assert!(first.harness().ends_with(HARNESS));
        let second = build("fn main() { println!(\"new\") }").unwrap();
        assert_eq!(says(&second), "new");

        // A source from long ago, as a copy that keeps the times of files brings it.
        write(&source, "fn main() { println!(\"dated back\") }");
        let file = fs::File::options()
            .write(true)
            .open(workspace.0.join(&source));
        file.unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
        // The worker is not named here: it has to go because it is in the workspace.
        forget(cargo(), HARNESS).unwrap();
        let third = Programs::build(cargo(), &["--release"]).unwrap();
        assert_eq!(says(&third), "dated back");

        // The one from before still lies there.
        let error = build("not a program").err().unwrap();
        assert!(error.contains("could not build"), "{error}");
        assert_eq!(says(&third), "dated back");
    }
}
