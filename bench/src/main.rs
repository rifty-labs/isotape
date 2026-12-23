//! Measures what isotape costs over bare V8. See `bench/README.md`.

mod driver;
mod engine;
mod machine;
mod report;
mod scenarios;
mod stats;
mod sys;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};

use driver::{Engine, Plan, SIDES};
use machine::{Load, Others, ask, command};
use report::{Build, FORMAT, Measured, Report, Side};
use scenarios::Scenario;

const USAGE: &str = "\
Measures what isotape costs over bare V8. See bench/README.md.

usage: cargo run -p isotape-bench                       measure everything and write a result
       cargo run -p isotape-bench -- try [scenario...]  a short run on any machine, never valid
       cargo run -p isotape-bench -- show FILE          print a result again
       cargo run -p isotape-bench -- check              run every scenario once, no times";

/// The features V8 is built with: with pointer compression, and without.
const BUILDS: [&[&str]; 2] = [&["ptrcomp"], &[]];

const FULL: Plan = Plan {
    launches: 12,
    warm_up: 30,
    per_turn: 10,
    processes_per_turn: 2,
};
const TRIAL: Plan = Plan {
    launches: 3,
    ..FULL
};

/// A run gives up when this many launches were disturbed.
const MOST_THROWN_AWAY: usize = 20;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args[..] {
        [] => measure(FULL, scenarios::all(), true),
        ["try", ref ids @ ..] => choose(ids).and_then(|scenarios| measure(TRIAL, scenarios, false)),
        ["show", file] => show(file),
        ["check"] => check(),
        ["engine", side] => engine::serve(side),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("isotape-bench: {message}");
            ExitCode::FAILURE
        }
    }
}

fn choose(ids: &[&str]) -> Result<Vec<Scenario>, String> {
    let mut all = scenarios::all();
    if let Some(id) = ids.iter().find(|id| !all.iter().any(|one| one.id == **id)) {
        let known: Vec<&str> = all.iter().map(|one| one.id.as_str()).collect();
        return Err(format!("no scenario {id}; there are {}", known.join(", ")));
    }
    all.retain(|one| ids.is_empty() || ids.contains(&one.id.as_str()));
    Ok(all)
}

/// A strict run writes a valid result or none. The other kind always says why it is not valid.
fn measure(plan: Plan, scenarios: Vec<Scenario>, strict: bool) -> Result<(), String> {
    let started = ask("date", &["-u", "+%Y-%m-%dT%H%MZ"])?;
    let commit = ask("git", &["rev-parse", "HEAD"])?;
    let mut complaints = Vec::new();
    if let Some(complaint) = changed_files()? {
        complaints.push(complaint);
    }
    if let Some(file) = cargo_settings(cargo_directories()) {
        complaints.push(format!(
            "cargo takes settings from {}, which can change the build, and a result would not \
             show it; move the file away for the run",
            file.display()
        ));
    }
    if strict && !complaints.is_empty() {
        return Err(complaints.join("; "));
    }

    let programs: Vec<PathBuf> = BUILDS
        .iter()
        .map(|features| build(features))
        .collect::<Result<_, _>>()?;
    let load = if strict {
        machine::wait_for_quiet()?
    } else {
        Load::now()?
    };
    complaints.extend(load.complaint());

    let mut thrown_away = 0;
    let mut others_at_most = Others::default();
    let mut builds = Vec::new();
    for (features, program) in BUILDS.iter().zip(&programs) {
        let mut identities = None;
        let mut measured = Vec::new();
        for scenario in &scenarios {
            eprintln!("measuring {} with {features:?}", scenario.id);
            let mut sides: Vec<Side> = SIDES
                .iter()
                .map(|(name, _)| Side {
                    name: (*name).into(),
                    launches: Vec::new(),
                })
                .collect();
            let mut number = 0;
            while number < plan.launches {
                let before = sys::ticks()?;
                let launch = driver::launch(program, scenario, &plan, number)?;
                let others = sys::ticks()?.others_since(&before);
                let trouble = sys::trouble()?;
                for identity in &launch.identities {
                    driver::verify(identity, features.contains(&"ptrcomp"))?;
                }
                if *identities.get_or_insert_with(|| launch.identities.clone()) != launch.identities
                {
                    return Err("V8 or its flags changed during the run".into());
                }
                if others.is_too_much() || trouble.is_some() {
                    let reason = match &trouble {
                        Some(trouble) => trouble.clone(),
                        None => format!("others took {others}"),
                    };
                    thrown_away += 1;
                    if strict && thrown_away > MOST_THROWN_AWAY {
                        return Err(format!(
                            "the machine did not stay quiet: {thrown_away} launches were \
                             disturbed, the last because {reason}. Nothing was written"
                        ));
                    }
                    if strict {
                        eprintln!("{reason}; once more");
                        if trouble.is_some() {
                            // It does not go away while we work.
                            machine::wait_for_quiet()?;
                        }
                        continue;
                    }
                }
                others_at_most = others_at_most.or_worse(others);
                for (side, median) in sides.iter_mut().zip(launch.medians) {
                    side.launches.push(median);
                }
                number += 1;
            }
            measured.push(Measured {
                id: scenario.id.clone(),
                title: scenario.title.clone(),
                sides,
            });
        }
        builds.push(Build {
            v8_features: features.iter().map(|&name| name.into()).collect(),
            v8: identities.ok_or("nothing was measured")?,
            scenarios: measured,
        });
    }

    if strict && (ask("git", &["rev-parse", "HEAD"])? != commit || changed_files()?.is_some()) {
        return Err("the sources changed during the run. Nothing was written".into());
    }
    if !strict {
        if thrown_away > 0 {
            complaints.push(format!("{thrown_away} launches were disturbed and kept"));
            thrown_away = 0;
        }
        complaints.push(format!(
            "a trial with {} launches per scenario",
            plan.launches
        ));
    }
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    let report = Report {
        format: FORMAT,
        not_valid_because: complaints,
        started: started.clone(),
        commit: commit.clone(),
        platform: platform.clone(),
        rustc: ask("rustc", &["--version"])?,
        machine: sys::facts()?,
        load,
        launches_thrown_away: thrown_away,
        others_at_most,
        builds,
    };

    let directory = if strict {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("results")
    } else {
        target_directory()
    };
    let name = if strict {
        format!("{started}-{platform}-{}", &commit[..8])
    } else {
        "trial".into()
    };
    let json = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
    for (extension, text) in [("json", json + "\n"), ("txt", report.to_string())] {
        let file = directory.join(format!("{name}.{extension}"));
        fs::write(&file, text)
            .map_err(|error| format!("cannot write {}: {error}", file.display()))?;
        eprintln!("wrote {}", file.display());
    }
    print!("{report}");
    Ok(())
}

/// Lists what is not committed, for [`ask`].
const CHANGES: &[&str] = &[
    "status",
    "--porcelain",
    // Git can be set to leave new files out, and cargo builds with them all the same.
    "--untracked-files=normal",
    "--",
    ":/",
    ":(exclude,top)bench/results",
];

/// A result names a commit, so the commit must be what was measured.
fn changed_files() -> Result<Option<String>, String> {
    let first = ask("git", CHANGES)?;
    Ok((!first.is_empty()).then(|| format!("there are changes that are not committed: {first}")))
}

fn target_directory() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent();
    root.expect("bench/ is in the workspace")
        .join("target/bench")
}

/// Builds the engines as isotape is released, with these features, and gives the program.
/// Each feature set has a target directory of its own, see [`driver::verify`].
fn build(features: &[&str]) -> Result<PathBuf, String> {
    let name = if features.is_empty() {
        "none".into()
    } else {
        features.join("-")
    };
    let directory = target_directory().join(name);
    eprintln!("building into {}", directory.display());
    let output = command(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["build", "--locked", "--release", "--no-default-features"])
        .args([
            "-p",
            env!("CARGO_PKG_NAME"),
            "--features",
            &features.join(","),
        ])
        // Cargo says where the program is, so a stale one from elsewhere cannot be taken.
        .arg("--message-format=json-render-diagnostics")
        .env("CARGO_TARGET_DIR", &directory)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start cargo: {error}"))?;
    if !output.status.success() {
        return Err("the build failed".into());
    }
    let messages = String::from_utf8_lossy(&output.stdout);
    let mut programs = messages.lines().filter_map(|line| {
        let message: serde_json::Value = serde_json::from_str(line).ok()?;
        Some(PathBuf::from(message["executable"].as_str()?))
    });
    programs.next_back().ok_or("cargo built no program".into())
}

/// Where cargo looks for settings. The repository has none, and git may ignore those in it.
fn cargo_directories() -> impl Iterator<Item = PathBuf> {
    let home = std::env::var_os("CARGO_HOME").map(PathBuf::from);
    let default = std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo"));
    let above = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors();
    let above = above.map(|directory| directory.join(".cargo"));
    home.or(default).into_iter().chain(above)
}

/// The first file with settings for cargo in one of these directories.
fn cargo_settings(directories: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let mut files = directories
        .into_iter()
        .flat_map(|directory| ["config.toml", "config"].map(|name| directory.join(name)));
    files.find(|file| file.exists())
}

fn show(file: &str) -> Result<(), String> {
    let text = fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))?;
    let report: Report = serde_json::from_str(&text)
        .map_err(|error| format!("{file} is not a result of this harness: {error}"))?;
    if report.format != FORMAT {
        return Err(format!("{file} has format {}, not {FORMAT}", report.format));
    }
    print!("{report}");
    Ok(())
}

/// For CI: the engines of this very build do every scenario and agree on their V8. Says
/// nothing about time.
fn check() -> Result<(), String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut identities = Vec::new();
    for scenario in scenarios::all() {
        for (_, side) in SIDES {
            let mut engine = Engine::start(&program, side, &scenario)?;
            engine.samples(1)?;
            let identity = engine.identity()?;
            engine.finish()?;
            driver::verify(&identity, cfg!(feature = "ptrcomp"))?;
            identities.push(identity);
        }
        println!("{}: ran", scenario.id);
    }
    driver::agree(&identities)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A new directory, gone again with all that is in it when the test ends.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let name = format!("isotape-bench-{name}-{}", std::process::id());
            let path = std::env::temp_dir().join(name);
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_new_file_is_a_change_even_if_git_is_set_to_hide_it() {
        let repository = Scratch::new("git");
        let git = |args: &[&str]| {
            let mut git = command("git");
            let output = git.args(args).current_dir(&repository.0).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "--quiet"]);
        git(&["config", "status.showUntrackedFiles", "no"]);
        fs::write(repository.0.join("build.rs"), "").unwrap();
        assert_eq!(git(CHANGES), "?? build.rs\n");
    }

    #[test]
    fn settings_for_cargo_are_looked_for_in_the_repository_too() {
        // Git can ignore them there, and then they are not in the commit.
        let bench = Path::new(env!("CARGO_MANIFEST_DIR"));
        let places: Vec<_> = cargo_directories().collect();
        for directory in [bench, bench.parent().unwrap()] {
            assert!(places.contains(&directory.join(".cargo")), "{places:?}");
        }
    }

    #[test]
    fn settings_for_cargo_are_found_in_every_directory() {
        let directory = Scratch::new("cargo");
        let directories = || ["/nowhere".into(), directory.0.clone()];
        assert_eq!(cargo_settings(directories()), None);
        let file = directory.0.join("config.toml");
        fs::write(&file, "").unwrap();
        assert_eq!(cargo_settings(directories()), Some(file));
    }
}
