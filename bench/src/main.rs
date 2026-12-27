//! Measures what isotape costs over bare V8. See `bench/README.md`.

mod driver;
mod engine;
mod machine;
mod programs;
mod report;
mod scenarios;
mod spare;
mod stats;
mod sys;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use driver::{Engine, Plan, SIDES};
use machine::{Load, Others, ask, ask_all, command, hand_on};
use programs::Programs;
use report::{Build, FORMAT, Limits, Measured, Report, Side};
use scenarios::{Measure, Scenario};

const USAGE: &str = "\
Measures what isotape costs over bare V8. See bench/README.md.

usage: cargo run -p isotape-bench                       measure the default suite and write a result
       cargo run -p isotape-bench -- only SCENARIO...   measure just these and write a result
       cargo run -p isotape-bench -- try [scenario...]  a short run on any machine, never valid
                                                        on request with only or try: host-call, host-call-full-heap
       cargo run -p isotape-bench -- show FILE          print a result again
       cargo run -p isotape-bench -- check              build, then run every scenario once, no times
       cargo run --release -p isotape-bench -- spare    isolates made ahead, any machine, never valid";

/// The V8 a result is about. All of them are measured.
struct V8 {
    /// Of the directory it is built into.
    name: &'static str,
    /// Of this crate.
    features: &'static [&'static str],
    /// What these mean for the `v8` crate.
    v8_features: &'static [&'static str],
    /// How the name of its prebuilt library begins.
    library: &'static str,
}

const BUILDS: [V8; 2] = [
    V8 {
        name: "ptrcomp",
        features: &["ptrcomp"],
        v8_features: &["default", "v8_enable_pointer_compression"],
        library: "librusty_v8_ptrcomp_release_",
    },
    V8 {
        name: "none",
        features: &[],
        v8_features: &["default"],
        library: "librusty_v8_release_",
    },
];

/// Of the files in the release that all builds take V8 from: docs/v8-bump.md.
const HASHES: &str = include_str!("../../.cargo/v8/SHA256SUMS");

impl V8 {
    /// The hash of the prebuilt library. The build fails if it finds one with another.
    fn sha256(&self, platform: &str) -> Result<&'static str, String> {
        let target = match platform {
            "linux-x86_64" => "x86_64-unknown-linux-gnu",
            "macos-aarch64" => "aarch64-apple-darwin",
            _ => {
                return Err(format!(
                    "the harness does not run on {platform}: isotape has no V8 for it"
                ));
            }
        };
        let file = format!("{}{target}.a.gz", self.library);
        let mut hashes = HASHES.lines().filter_map(|line| line.split_once("  "));
        let found = hashes.find(|(_, name)| *name == file);
        found
            .map(|(hash, _)| hash)
            .ok_or_else(|| format!(".cargo/v8/SHA256SUMS has no {file}"))
    }
}

/// The version of the `v8` crate in use.
fn v8_crate() -> &'static str {
    let lock = include_str!("../../Cargo.lock");
    let found = lock.split_once("name = \"v8\"\nversion = \"");
    let version = found.and_then(|(_, rest)| rest.split_once('"'));
    version.expect("Cargo.lock names the v8 crate").0
}

/// Where the `v8` crate downloads through. No other program needs them.
const PROXIES: [&str; 8] = [
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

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

/// So many launches may be disturbed and done again. One more ends the run without a result.
pub const MOST_THROWN_AWAY: usize = 20;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = match args[..] {
        [] | ["only" | "try", ..] => measure(&args),
        ["show", file] => show(file),
        ["check"] => check(),
        ["engine", side] => engine::serve(side),
        ["spare"] => spare::report(),
        ["spare-engine", id, on, callers, pauses] => spare::serve(id, on, callers, pauses),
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

struct Selection {
    strict: bool,
    scenarios: Vec<Scenario>,
}

fn selection(args: &[&str]) -> Result<Selection, String> {
    let (strict, scenarios) = match args {
        [] => (true, scenarios::all()),
        ["only"] => {
            return Err("name at least one scenario after `only`. See bench/README.md".into());
        }
        ["only", ids @ ..] => (true, choose(ids)?),
        ["try", ids @ ..] => (false, choose(ids)?),
        _ => return Err(USAGE.into()),
    };
    Ok(Selection { strict, scenarios })
}

fn choose(ids: &[&str]) -> Result<Vec<Scenario>, String> {
    if ids.is_empty() {
        return Ok(scenarios::all());
    }
    let mut all = scenarios::every();
    if let Some(id) = ids.iter().find(|id| !all.iter().any(|one| one.id == **id)) {
        let known: Vec<&str> = all.iter().map(|one| one.id.as_str()).collect();
        return Err(format!(
            "no scenario {id:?}; there are {}",
            known.join(", ")
        ));
    }
    all.retain(|one| ids.contains(&one.id.as_str()));
    Ok(all)
}

/// Save the selection in the heading. A later `show` need not know which scenarios
/// were in the default suite at this commit.
fn heading(args: &[&str], scenario: &Scenario) -> String {
    if matches!(args, ["only", ..]) {
        format!("selected scenario {}: {}", scenario.id, scenario.title)
    } else {
        scenario.title.clone()
    }
}

/// A strict run writes a valid result or none. The other kind always says why it is not valid.
fn measure(args: &[&str]) -> Result<(), String> {
    let Selection { strict, scenarios } = selection(args)?;
    let plan = if strict { FULL } else { TRIAL };
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    // Before anybody is told to install something for it.
    BUILDS[0].sha256(&platform)?;
    let started = ask("date", &["-u", "+%Y-%m-%dT%H:%M:%SZ"])?;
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
    // Both before the builds, which take minutes.
    let node = driver::node()?;
    complaints.extend(sys::obstacle()?);
    if strict && !complaints.is_empty() {
        return Err(complaints.join("; "));
    }
    match std::env::var(BUILT_ANEW) {
        Err(_) => return go_on_built_anew(&platform, &commit, args),
        Ok(built) if built != commit => return Err(SOURCES_CHANGED.into()),
        Ok(_) => {}
    }

    let programs: Vec<Programs> = BUILDS
        .iter()
        .map(|v8| build(v8, v8.sha256(&platform)?))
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
    for (v8, programs) in BUILDS.iter().zip(&programs) {
        let mut identities = None;
        let mut measured = Vec::new();
        for scenario in &scenarios {
            eprintln!("measuring {} with {}", scenario.id, v8.name);
            let mut sides = Side::for_measurement(SIDES);
            let mut samples_per_launch = 0;
            let mut number = 0;
            while number < plan.launches {
                let before = sys::ticks()?;
                let launch = driver::launch(programs, scenario, &plan, number)?;
                let others = sys::ticks()?.others_since(&before);
                let slowed_down = match sys::obstacle()? {
                    Some(obstacle) => Some(obstacle),
                    None => sys::heat()?,
                };
                for identity in &launch.identities {
                    driver::verify(identity, v8.features.contains(&"ptrcomp"))?;
                }
                if *identities.get_or_insert_with(|| launch.identities.clone()) != launch.identities
                {
                    return Err("V8 or its flags changed during the run".into());
                }
                if others.is_too_much() || slowed_down.is_some() {
                    let reason = match &slowed_down {
                        Some(reason) => reason.clone(),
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
                        if slowed_down.is_some() {
                            // It does not go away while we work.
                            machine::wait_for_quiet()?;
                        }
                        continue;
                    }
                }
                others_at_most = others_at_most.or_worse(others);
                samples_per_launch = launch.samples;
                for (side, median) in sides.iter_mut().zip(launch.medians) {
                    side.launches.push(median);
                }
                number += 1;
            }
            measured.push(Measured {
                id: scenario.id.clone(),
                title: heading(args, scenario),
                samples_per_launch,
                sides,
            });
        }
        builds.push(Build {
            v8_features: v8.v8_features.iter().map(|&name| name.into()).collect(),
            v8_crate: v8_crate().into(),
            v8_archive_sha256: v8.sha256(&platform)?.into(),
            v8: identities.ok_or("nothing was measured")?,
            uncounted_malloc: !v8.features.contains(&"ptrcomp"),
            scenarios: measured,
        });
    }

    if strict && (ask("git", &["rev-parse", "HEAD"])? != commit || changed_files()?.is_some()) {
        return Err(SOURCES_CHANGED.into());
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
    let report = Report {
        format: FORMAT,
        not_valid_because: complaints,
        started: started.clone(),
        commit: commit.clone(),
        platform: platform.clone(),
        rustc: ask("rustc", &["--version"])?,
        node: Some(node),
        machine: sys::facts()?,
        plan,
        limits: Limits::now(),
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
        // Not every system takes a colon in the name of a file.
        format!("{}-{platform}-{}", started.replace(':', ""), &commit[..8])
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
    if !first.is_empty() {
        return Ok(Some(format!(
            "there are changes that are not committed: {first}"
        )));
    }
    let ignored = ask("git", IGNORED)?;
    if !ignored.is_empty() {
        return Ok(Some(format!(
            "git ignores {ignored}, but cargo can build with it, and it is not in the commit; \
             move the file away for the run"
        )));
    }
    let files = ask_all("git", FILES)?;
    Ok(hidden_from_git(&files).map(|file| {
        format!(
            "git is told not to look for changes in {file}. `git update-index --really-refresh` \
             and `git sparse-checkout disable` undo that; core.ignoreStat must be off"
        )
    }))
}

/// Lists the ignored files that cargo would build with. It takes a `build.rs` or a program in
/// `src/bin` without being told, and so does rustup `rust-toolchain`.
const IGNORED: &[&str] = &[
    "ls-files",
    "--others",
    "--ignored",
    "--exclude-standard",
    "--",
    ":(top,glob)**/*.rs",
    ":(top)rust-toolchain",
    ":(exclude,top,glob)**/target/**",
];

/// Lists all files with a letter in front that says how git treats them.
const FILES: &[&str] = &["ls-files", "-v", "--", ":/"];

/// The first file whose changes git does not report. `core.ignoreStat` marks files that way, and
/// so do `git update-index --assume-unchanged` and `--skip-worktree`.
fn hidden_from_git(files: &str) -> Option<&str> {
    let mut marked = files.lines().filter_map(|line| line.split_once(' '));
    marked.find(|(mark, _)| *mark != "H").map(|(_, file)| file)
}

fn target_directory() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent();
    root.expect("bench/ is in the workspace")
        .join("target/bench")
}

/// Without pointer compression the worker starts only if it is built with this: it cannot count what that V8
/// takes from malloc.
const UNCOUNTED: &str = "isotape-worker/uncounted-for-bench";

fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

/// Builds the engines as isotape is released, with this V8. Each V8 has a target directory of its
/// own, see [`driver::verify`].
fn build(v8: &V8, sha256: &str) -> Result<Programs, String> {
    let directory = target_directory().join(v8.name);
    eprintln!("building into {}", directory.display());
    let cargo = || {
        let mut cargo = command(cargo());
        hand_on(&mut cargo, &PROXIES);
        cargo
            .env("CARGO_TARGET_DIR", &directory)
            .env("RUSTY_V8_ARCHIVE_SHA256", sha256)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stderr(Stdio::inherit());
        cargo
    };
    // The `v8` crate checks the library it has downloaded, but cargo runs that check only when
    // it thinks it must. After this it always must. The download itself stays.
    programs::forget(cargo(), "v8")?;
    let mut features = v8.features.to_vec();
    if !v8.features.contains(&"ptrcomp") {
        features.push(UNCOUNTED);
    }
    let features = features.join(",");
    let options = [
        "--release",
        "--no-default-features",
        "--features",
        &features,
    ];
    Programs::build(cargo(), &options)
}

const SOURCES_CHANGED: &str = "the sources changed during the run. Nothing was written";

/// Tells a harness that [`go_on_built_anew`] has started it, and the commit it was built from.
const BUILT_ANEW: &str = "ISOTAPE_BENCH_BUILT_ANEW";

/// The scenarios and the arithmetic are in this very program, and `cargo run` may have taken an old one
/// for new, see [`Programs`]. So it is built like the engines, and the new one takes the place of this
/// process. Only an error comes back.
fn go_on_built_anew(platform: &str, commit: &str, args: &[&str]) -> Result<(), String> {
    let [v8, ..] = &BUILDS;
    let programs = build(v8, v8.sha256(platform)?)?;
    let error = rebuilt(programs.harness(), commit, args).exec();
    Err(format!("cannot start the harness built just now: {error}"))
}

fn rebuilt(harness: &Path, commit: &str, args: &[&str]) -> Command {
    let mut command = Command::new(harness);
    command.args(args).env(BUILT_ANEW, commit);
    command
}

/// The one file with settings that belongs to isotape: it says which V8 to take. It is in the commit, and
/// [`changed_files`] sees when it differs.
fn own_settings() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent();
    root.expect("bench/ is in the workspace")
        .join(".cargo/config.toml")
}

/// Where cargo looks for settings. Git may ignore those in the repository.
fn cargo_directories() -> impl Iterator<Item = PathBuf> {
    let home = std::env::var_os("CARGO_HOME").map(PathBuf::from);
    let default = std::env::var_os("HOME").map(|home| Path::new(&home).join(".cargo"));
    let above = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors();
    let above = above.map(|directory| directory.join(".cargo"));
    home.or(default).into_iter().chain(above)
}

/// The first file with settings for cargo in one of these directories, but for our own.
fn cargo_settings(directories: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    let mut files = directories
        .into_iter()
        .flat_map(|directory| ["config.toml", "config"].map(|name| directory.join(name)));
    files.find(|file| file.exists() && *file != own_settings())
}

fn show(file: &str) -> Result<(), String> {
    let text = fs::read_to_string(file).map_err(|error| format!("cannot read {file}: {error}"))?;
    let report = Report::parse(&text).map_err(|error| format!("cannot show {file}: {error}"))?;
    print!("{report}");
    Ok(())
}

/// For CI: the engines do every scenario and agree on their V8. Says nothing about time.
///
/// They are built like the harness that runs here, by the same cargo in the same environment, so for the
/// most part they are there already.
fn check() -> Result<(), String> {
    driver::node()?;
    let mut cargo = Command::new(cargo());
    cargo.current_dir(env!("CARGO_MANIFEST_DIR"));
    let mut options = Vec::new();
    if !cfg!(debug_assertions) {
        options.push("--release");
    }
    if !cfg!(feature = "ptrcomp") {
        options.extend(["--no-default-features", "--features", UNCOUNTED]);
    }
    let programs = Programs::build(cargo, &options)?;
    for program in [programs.harness(), programs.worker()] {
        println!("checking {}", program.display());
    }
    let mut identities = Vec::new();
    for scenario in scenarios::every() {
        for side in SIDES {
            let mut engine = Engine::start(&programs, side.engine, &scenario)?;
            match scenario.measure {
                Measure::NewProcess => engine.first_run(sys::now()).map(drop)?,
                // Bare V8 to its result has made the isolate of the second run before.
                Measure::RunAfterPause | Measure::NewTenantAfterPause => {
                    engine.samples(2).map(drop)?
                }
                // A known program starts from what V8 compiled in the third run at the latest.
                _ if scenario.is_known => engine.samples(4).map(drop)?,
                _ => engine.samples(1).map(drop)?,
            }
            let identity = engine.identity()?;
            engine.finish()?;
            driver::verify(&identity, cfg!(feature = "ptrcomp"))?;
            identities.push(identity);
        }
        println!("{}: ran", scenario.id);
    }
    driver::agree(&identities)?;
    spare::check(programs.harness())?;
    println!("isolates made ahead: ran");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_needs_at_least_one_name_and_every_name_must_match() {
        for args in [
            &["only"][..],
            &["only", ""],
            &["only", "host-call", "host-calls"],
            &["only", "try", "empty"],
            &["try", "host-calls"],
        ] {
            let error = selection(args).err().unwrap();
            assert!(error.contains("scenario"), "{args:?}: {error}");
        }
    }

    #[test]
    fn only_runs_the_named_scenarios_once_each_in_suite_order() {
        let args = [
            "only",
            "host-call-full-heap",
            "empty",
            "host-call",
            "agent-turn-after-pause",
            "empty",
        ];
        let run = selection(&args).unwrap();
        assert!(run.strict);
        let ids: Vec<_> = run.scenarios.iter().map(|one| one.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "empty",
                "agent-turn-after-pause",
                "host-call",
                "host-call-full-heap"
            ]
        );
        let trial = selection(&["try", "host-call"]).unwrap();
        assert!(!trial.strict);
        assert_eq!(trial.scenarios.len(), 1);
        assert_eq!(trial.scenarios[0].id, "host-call");
    }

    #[test]
    fn show_keeps_the_selection_even_for_a_scenario_in_the_default_suite() {
        let args = ["only", "empty"];
        let run = selection(&args).unwrap();
        let example = fs::read_to_string(format!("src/format-{FORMAT}.json")).unwrap();
        let mut report = Report::parse(&example).unwrap();
        let measured = &mut report.builds[0].scenarios[0];
        assert_eq!(measured.id, run.scenarios[0].id);
        measured.title = heading(&args, &run.scenarios[0]);
        let text = serde_json::to_string(&report).unwrap();
        let shown = Report::parse(&text).unwrap().to_string();
        assert!(shown.contains("selected scenario empty: fresh isolate, empty program"));
        assert!(shown.contains("[NOT VALID]"));
    }

    #[test]
    fn show_keeps_each_selected_scenarios_own_controls() {
        let args = [
            "only",
            "agent-turn-after-pause",
            "host-call",
            "host-call-full-heap",
        ];
        let run = selection(&args).unwrap();
        let example = || Report::parse(include_str!("format-6.json")).unwrap();
        let mut report = example();
        let measured = &mut report.builds[0].scenarios;
        measured.clear();
        for scenario in run.scenarios {
            let mut entry = example().builds[0].scenarios.pop().unwrap();
            entry.title = heading(&args, &scenario);
            entry.id = scenario.id;
            // Only the full-heap scenario fails its Node control.
            if entry.id == "host-call-full-heap" {
                let again = entry
                    .sides
                    .iter_mut()
                    .find(|s| s.name == driver::RESULT_AGAIN.name)
                    .unwrap();
                again.launches.fill(7e6);
            }
            measured.push(entry);
        }
        let saved = serde_json::to_string(&report).unwrap();
        let shown = Report::parse(&saved).unwrap().to_string();
        let sections: Vec<_> = shown.split("selected scenario ").skip(1).collect();
        assert_eq!(sections.len(), 3, "{shown}");
        for (section, id) in sections.iter().zip(&args[1..]) {
            assert!(section.starts_with(&format!("{id}: ")), "{shown}");
            assert!(
                section.contains("overhead +1.000 ms (1.20x), spread 0.010 ms"),
                "{shown}"
            );
            if *id == "host-call-full-heap" {
                assert!(
                    section.contains("no result: bare V8 to its result measured twice"),
                    "{shown}"
                );
                assert!(!section.contains("isotape from Node"), "{shown}");
            } else {
                assert!(
                    section.contains("overhead +2.000 ms (1.50x), spread 0.200 ms"),
                    "{shown}"
                );
            }
        }
    }

    #[test]
    fn neither_default_suite_includes_the_long_host_calls() {
        for (args, strict) in [(&[][..], true), (&["try"][..], false)] {
            let run = selection(args).unwrap();
            assert_eq!(run.strict, strict);
            assert_eq!(run.scenarios.len(), 13);
            assert!(
                run.scenarios
                    .iter()
                    .any(|one| one.id == "agent-turn-after-pause")
            );
            assert!(run.scenarios.iter().any(|one| one.id == "empty"));
            for id in ["host-call", "host-call-full-heap"] {
                assert!(!run.scenarios.iter().any(|one| one.id == id));
            }
        }
    }

    #[test]
    fn the_rebuilt_harness_gets_the_selection_verbatim() {
        let args = [
            "only",
            "host-call-full-heap",
            "agent-turn-after-pause",
            "host-call",
        ];
        let command = rebuilt(Path::new("isotape-bench"), "commit", &args);
        assert!(command.get_args().eq(args.map(std::ffi::OsStr::new)));
    }

    /// A new directory, gone again with all that is in it when the test ends.
    pub struct Scratch(pub PathBuf);

    impl Scratch {
        pub fn new(name: &str) -> Self {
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
    fn a_change_is_found_even_if_git_is_set_to_hide_it() {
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

        // Set like this, git does not notice when a file changes that it knows.
        git(&["config", "core.ignoreStat", "true"]);
        git(&["add", "build.rs"]);
        git(&[
            "-c",
            "user.name=a",
            "-c",
            "user.email=a",
            "commit",
            "-qm",
            "a",
        ]);
        fs::write(repository.0.join("build.rs"), "changed").unwrap();
        assert_eq!(git(CHANGES), "");
        assert_eq!(hidden_from_git(&git(FILES)), Some("build.rs"));

        // The advice we give brings it back.
        git(&["config", "core.ignoreStat", "false"]);
        let mut refresh = command("git");
        refresh.args(["update-index", "--really-refresh"]);
        refresh.current_dir(&repository.0).output().unwrap();
        assert_eq!(hidden_from_git(&git(FILES)), None);
        assert_eq!(git(CHANGES), " M build.rs\n");
    }

    #[test]
    fn an_ignored_file_that_cargo_builds_with_is_found() {
        let repository = Scratch::new("ignored");
        let git = |args: &[&str]| {
            let mut git = command("git");
            let output = git.args(args).current_dir(&repository.0).output().unwrap();
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "--quiet"]);
        let ignored = "build.rs\nbin/\ntarget/\n.DS_Store\n";
        fs::write(repository.0.join(".git/info/exclude"), ignored).unwrap();
        for file in ["target/a.rs", "bench/target/a.rs", "bench/.DS_Store"] {
            let file = repository.0.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        assert_eq!(git(IGNORED), "");
        for file in ["bench/build.rs", "bench/src/bin/a.rs"] {
            let path = repository.0.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "").unwrap();
            assert_eq!(git(CHANGES), "");
            assert_eq!(git(IGNORED), format!("{file}\n"));
            fs::remove_file(path).unwrap();
        }
    }

    /// Whether a hash is right shows when something is built with it: in CI all but the one without pointer
    /// compression for macOS, and in a run of the harness that one, too.
    #[test]
    fn every_v8_we_measure_has_its_hash() {
        let mut hashes = Vec::new();
        for v8 in &BUILDS {
            for platform in ["linux-x86_64", "macos-aarch64"] {
                let hash = v8.sha256(platform).unwrap();
                assert_eq!(hash.len(), 64, "{} for {platform}", v8.name);
                assert!(!hashes.contains(&hash), "{} for {platform}", v8.name);
                hashes.push(hash);
            }
            assert!(v8.sha256("plan9-mips").is_err());
        }
        assert!(v8_crate().starts_with(|c: char| c.is_ascii_digit()));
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

    #[test]
    fn only_our_own_settings_for_cargo_are_allowed() {
        let ours = own_settings();
        assert!(ours.exists());
        let directory = || [ours.parent().unwrap().to_path_buf()];
        assert_eq!(cargo_settings(directory()), None);
        // Cargo takes this one before ours.
        assert!(!ours.with_extension("").exists());
        // The same name elsewhere is another file.
        let elsewhere = Scratch::new("cargo-elsewhere");
        let file = elsewhere.0.join("config.toml");
        fs::copy(&ours, &file).unwrap();
        assert_eq!(cargo_settings([elsewhere.0.clone()]), Some(file));
    }
}
