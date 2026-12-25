//! What is kept of a run, and how it is read.

use std::fmt::{self, Write};

use serde::{Deserialize, Serialize};

use crate::MOST_THROWN_AWAY;
use crate::driver::Plan;
use crate::engine::Identity;
use crate::machine::{Load, Machine, OTHERS_LIMIT, Others};
use crate::stats::{Comparison, median};
use crate::sys;

/// One file in `bench/results`. The overheads are not in it: they follow from the samples.
/// Files stay readable: `format-4.json` is one with invented numbers, and a test fails when the
/// fields no longer fit it.
#[derive(Serialize, Deserialize)]
pub struct Report {
    /// Raised when a field comes, goes or changes its meaning.
    pub format: u32,
    /// Empty for a valid run.
    pub not_valid_because: Vec<String>,
    /// UTC.
    pub started: String,
    pub commit: String,
    /// Such as `linux-x86_64`. Figures of one platform say nothing about another.
    pub platform: String,
    pub rustc: String,
    /// The Node that `isotape from Node` ran in. None where there is no such side.
    pub node: Option<String>,
    pub machine: Machine,
    pub plan: Plan,
    pub limits: Limits,
    /// Right before the first launch.
    pub load: Load,
    /// Launches that were disturbed, by other processes or by heat. They were done again.
    pub launches_thrown_away: usize,
    /// The most that others took during a launch that was kept.
    pub others_at_most: Others,
    pub builds: Vec<Build>,
}

/// What counted as quiet in this run.
#[derive(Serialize, Deserialize)]
pub struct Limits {
    pub others_processors: f64,
    /// None where the load average does not decide, see [`sys::LOAD_LIMIT`].
    pub load_average: Option<f64>,
    /// One more ends a run without a result.
    pub launches_thrown_away: usize,
}

impl Limits {
    pub fn now() -> Self {
        Self {
            others_processors: OTHERS_LIMIT,
            load_average: sys::LOAD_LIMIT,
            launches_thrown_away: MOST_THROWN_AWAY,
        }
    }
}

/// Everything measured with one V8.
#[derive(Serialize, Deserialize)]
pub struct Build {
    /// The version of the `v8` crate.
    pub v8_crate: String,
    /// Its features.
    pub v8_features: Vec<String>,
    /// Of the prebuilt library as it was downloaded. The build checks it.
    pub v8_archive_sha256: String,
    /// The V8 of each side, in the order of the sides in every scenario.
    pub v8: Vec<Identity>,
    /// What V8 takes from `malloc` was not counted in this build and had no limit. isotape runs
    /// programs so for measurements only, and counting takes time that is missing here.
    pub uncounted_malloc: bool,
    pub scenarios: Vec<Measured>,
}

#[derive(Serialize, Deserialize)]
pub struct Measured {
    pub id: String,
    pub title: String,
    /// How many samples each median is of. A sample is one run of the program, or one new process
    /// in the scenario of that; where a scenario is about one operation, it is the time of one.
    pub samples_per_launch: usize,
    /// The baseline first, then the baseline a second time, then the others.
    pub sides: Vec<Side>,
}

#[derive(Serialize, Deserialize)]
pub struct Side {
    pub name: String,
    /// The place of the side it is compared with. A baseline has none.
    pub base: Option<usize>,
    /// The median of each launch, in nanoseconds. The same place in every side is the same
    /// launch.
    #[serde(rename = "launch_medians_ns")]
    pub launches: Vec<f64>,
}

pub const FORMAT: u32 = 4;

impl Report {
    /// Reads a file that was written before, or says why it cannot be shown.
    pub fn parse(text: &str) -> Result<Self, String> {
        /// Another format may have other fields, so this one is read first.
        #[derive(Deserialize)]
        struct Any {
            format: u32,
        }
        let said =
            |error: serde_json::Error| format!("it is not a result of this harness: {error}");
        let Any { format } = serde_json::from_str(text).map_err(said)?;
        if format != FORMAT {
            return Err(format!(
                "it has format {format}, and this version reads {FORMAT}. Use the harness of the \
                 commit that wrote it"
            ));
        }
        let report: Self = serde_json::from_str(text).map_err(said)?;
        for build in &report.builds {
            for scenario in &build.scenarios {
                let sides = &scenario.sides;
                let launches = sides.first().map_or(0, |side| side.launches.len());
                let whole = sides.len() >= 2
                    && sides.len() == build.v8.len()
                    && launches > 0
                    && sides.iter().all(|side| {
                        side.launches.len() == launches
                            && side.base.is_none_or(|base| base < sides.len())
                    });
                if !whole {
                    return Err(format!(
                        "{} is not complete: {}",
                        scenario.id, scenario.title
                    ));
                }
            }
        }
        Ok(report)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Machine {
            processor,
            processors,
            power,
            system,
        } = &self.machine;
        writeln!(f, "isotape bench, commit {}, {}", self.commit, self.started)?;
        writeln!(
            f,
            "figures for {} only: {processor}, {processors} processors to use, {power}, {system}, {}{}",
            self.platform,
            self.rustc,
            self.node
                .iter()
                .map(|node| format!(", Node {node}"))
                .collect::<String>()
        )?;
        writeln!(
            f,
            "before the run: load average {:.2}, others {}\nduring it: others at most {}; launches \
             thrown away: {}",
            self.load.average, self.load.others, self.others_at_most, self.launches_thrown_away
        )?;
        if self.limits.load_average.is_none() {
            writeln!(
                f,
                "the load average decides nothing here: on macOS it can stay above 1 while the processors are idle"
            )?;
        }
        for reason in &self.not_valid_because {
            writeln!(f, "NOT VALID: {reason}")?;
        }
        for build in &self.builds {
            let Some(baseline) = build.v8.first() else {
                return writeln!(f, "\nno V8 in this file");
            };
            writeln!(
                f,
                "\nV8 {}, heap ceiling {:.1} GiB\nv8 crate {} with {}\narchive: sha256 {}\n\
                 flags: {}",
                baseline.version,
                baseline.heap_ceiling as f64 / f64::from(1 << 30),
                build.v8_crate,
                build.v8_features.join(", "),
                build.v8_archive_sha256,
                baseline.flags.join(" ")
            )?;
            let sides = build.scenarios.first().map_or(&[][..], |one| &one.sides);
            for (side, v8) in sides.iter().zip(&build.v8) {
                if v8.flags != baseline.flags {
                    writeln!(f, "flags of {}: {}", side.name, v8.flags.join(" "))?;
                }
            }
            if build.uncounted_malloc {
                writeln!(
                    f,
                    "what V8 takes from `malloc` is not counted here; isotape does not run so"
                )?;
            }
            let same_flags: Vec<bool> = build
                .v8
                .iter()
                .map(|side| side.flags == baseline.flags)
                .collect();
            for scenario in &build.scenarios {
                scenario.write(f, &same_flags, !self.not_valid_because.is_empty())?;
            }
        }
        Ok(())
    }
}

impl Measured {
    /// `same_flags` says of each side whether its V8 has the flags of the baseline.
    fn write(
        &self,
        f: &mut fmt::Formatter<'_>,
        same_flags: &[bool],
        not_valid: bool,
    ) -> fmt::Result {
        let mark = if not_valid { "  [NOT VALID]" } else { "" };
        let [baseline, again, others @ ..] = &self.sides[..] else {
            return writeln!(f, "\n  {}: no baseline in this file", self.title);
        };
        let middle = median(&baseline.launches);
        let unit = Unit::fitting(middle);
        let line = |name: &str, value: f64, rest: &str| {
            let mut line = format!("    {name:<24}{:>12}", unit.show(value));
            if !rest.is_empty() {
                let _ = write!(line, "   {rest}");
            }
            line + mark
        };
        writeln!(f, "\n  {}", self.title)?;
        writeln!(f, "{}", line(&baseline.name, middle, ""))?;

        let noise = Comparison::new(&baseline.launches, &again.launches);
        if noise.is_larger_than_spread() {
            return writeln!(
                f,
                "    no result: {} measured twice differs from itself by {}{mark}",
                baseline.name,
                unit.show(noise.overhead.abs())
            );
        }
        for (side, same_flags) in others.iter().zip(&same_flags[2..]) {
            let Some(base) = side.base else {
                writeln!(f, "{}", line(&side.name, median(&side.launches), ""))?;
                continue;
            };
            let baseline = &self.sides[base];
            // With V8's default flags bare V8 is the base, and the flags are what is added.
            let mut found = if *same_flags {
                Comparison::new(&baseline.launches, &side.launches)
            } else {
                Comparison::new(&side.launches, &baseline.launches)
            };
            // What the baseline strays from itself is noise in every comparison with it.
            found.spread = found.spread.max(noise.furthest);
            let spread = unit.show(found.spread);
            let rest = if !found.is_larger_than_spread() {
                format!("no difference found: it is within the spread of {spread}")
            } else {
                let sign = if found.overhead < 0.0 { "-" } else { "+" };
                let overhead = unit.show(found.overhead.abs());
                let doubt = if *same_flags && found.overhead < 0.0 {
                    "; faster than its baseline, so they do not do the same work"
                } else {
                    ""
                };
                let what = if *same_flags {
                    "overhead"
                } else {
                    "isotape's flags cost"
                };
                format!(
                    "{what} {sign}{overhead} ({:.2}x), spread {spread}{doubt}",
                    found.ratio
                )
            };
            writeln!(f, "{}", line(&side.name, median(&side.launches), &rest))?;
        }
        Ok(())
    }
}

/// One unit for a whole scenario, so that its lines can be compared by eye.
#[derive(Clone, Copy)]
struct Unit(f64, &'static str);

impl Unit {
    fn fitting(nanoseconds: f64) -> Self {
        match nanoseconds.abs() {
            n if n >= 1e6 => Self(1e6, "ms"),
            n if n >= 1e3 => Self(1e3, "µs"),
            _ => Self(1.0, "ns"),
        }
    }

    fn show(self, nanoseconds: f64) -> String {
        format!("{:.3} {}", nanoseconds / self.0, self.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(again: [f64; 3], core: [f64; 3], not_valid: bool) -> String {
        text_of([again, core, SAME], not_valid)
    }

    fn text_of([again, core, default_flags]: [[f64; 3]; 3], not_valid: bool) -> String {
        struct Shown(Measured, bool);
        impl fmt::Display for Shown {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write(f, &[true, true, true, false], self.1)
            }
        }
        let side = |name: &str, launches: [f64; 3]| Side {
            name: name.into(),
            base: (name != "bare V8").then_some(0),
            launches: launches.into(),
        };
        let measured = Measured {
            id: "x".into(),
            title: "x".into(),
            samples_per_launch: 1,
            sides: vec![
                side("bare V8", [2e6, 2.1e6, 1.9e6]),
                side("bare V8 again", again),
                side("isotape-core", core),
                side("bare V8, default flags", default_flags),
            ],
        };
        Shown(measured, not_valid).to_string()
    }

    const SAME: [f64; 3] = [2.01e6, 2.09e6, 1.9e6];

    /// A file with two sides and one scenario, as it is shown.
    fn file(flags: [&str; 2], sides: &str) -> Result<String, String> {
        let v8 = |flag: &str| {
            format!(
                r#"{{"version": "1", "flags": ["{flag}"], "cache_tag": 1, "heap_ceiling_bytes": 1}}"#
            )
        };
        let v8 = flags.map(v8).join(",");
        let none = r#"{"busy_processors": 0, "stolen_processors": 0}"#;
        let text = format!(
            r#"{{"format": {FORMAT}, "not_valid_because": [], "started": "", "commit": "",
            "platform": "", "rustc": "", "node": null, "launches_thrown_away": 0, "others_at_most": {none},
            "machine": {{"processor": "", "processors_to_use": 1, "power": "", "system": ""}},
            "plan": {{"launches": 1, "warm_up_samples": 0, "samples_per_turn": 1,
            "processes_per_turn": 1}},
            "limits": {{"others_processors": 0, "load_average": 0, "launches_thrown_away": 0}},
            "load": {{"load_average": 0, "others": {none}}},
            "builds": [{{"v8_crate": "", "v8_features": [], "v8_archive_sha256": "",
            "uncounted_malloc": true, "v8": [{v8}],
            "scenarios": [{{"id": "x", "title": "some title", "samples_per_launch": 1,
            "sides": [{sides}]}}]}}]}}"#
        );
        Report::parse(&text).map(|report| report.to_string())
    }

    fn side(name: &str, launches: &str) -> String {
        side_against("0", name, launches)
    }

    fn side_against(base: &str, name: &str, launches: &str) -> String {
        format!(r#"{{"name": "{name}", "base": {base}, "launch_medians_ns": [{launches}]}}"#)
    }

    #[test]
    fn a_side_is_compared_with_its_own_baseline() {
        let measured = Measured {
            id: "x".into(),
            title: "x".into(),
            samples_per_launch: 1,
            sides: [
                ("bare V8", None, 5e6),
                ("bare V8 again", Some(0), 5e6),
                ("bare V8 to its result", None, 4e6),
                ("isotape from Node", Some(2), 6e6),
            ]
            .map(|(name, base, median)| Side {
                name: name.into(),
                base,
                launches: vec![median],
            })
            .into(),
        };
        struct Shown(Measured);
        impl fmt::Display for Shown {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.write(f, &[true; 4], false)
            }
        }
        let text = Shown(measured).to_string();
        let lines: Vec<_> = text.lines().collect();
        assert!(lines[3].ends_with("4.000 ms"), "{text}");
        assert!(lines[4].contains("overhead +2.000 ms (1.50x)"), "{text}");
    }

    const EXAMPLE: &str = include_str!("format-4.json");

    #[test]
    fn the_format_has_the_fields_its_number_stands_for() {
        // One number in it has many digits: read without care, it loses the last.
        //
        // Red? Raise `FORMAT`, add an example with the new number, and see to it that `show`
        // still reads the results that are committed.
        let report = Report::parse(EXAMPLE).unwrap();
        assert_eq!(
            serde_json::to_string_pretty(&report).unwrap() + "\n",
            EXAMPLE
        );
        assert!(report.to_string().contains("overhead +1.000 ms (1.20x)"));
    }

    #[test]
    fn a_result_says_when_the_load_average_did_not_decide() {
        let sentence = "the load average decides nothing here";
        let mut report = Report::parse(EXAMPLE).unwrap();
        assert!(!report.to_string().contains(sentence));
        report.limits.load_average = None;
        let text = serde_json::to_string(&report).unwrap();
        let shown = Report::parse(&text).unwrap().to_string();
        assert!(
            shown.contains("before the run: load average 0.50"),
            "{shown}"
        );
        assert!(shown.contains(sentence), "{shown}");
    }

    #[test]
    fn a_damaged_file_is_refused_with_a_reason() {
        let file = |sides: &str| file(["--a", "--a"], sides);
        let side = |launches: &str| side("a", launches);
        assert!(file(&[side("1, 2"), side("1, 2")].join(",")).is_ok());
        for sides in [
            vec![],
            vec![side("1")],
            vec![side(""), side("")],
            vec![side("1, 2"), side("1")],
            vec![side("1"), side("1"), side("1")],
            vec![side("1"), side_against("2", "a", "1")],
        ] {
            let error = file(&sides.join(",")).unwrap_err();
            assert!(error.contains("some title"), "{error}");
        }
        assert!(Report::parse("{").is_err());
    }

    #[test]
    fn a_file_of_another_format_is_named_as_one_whatever_its_fields_are() {
        let error = Report::parse(r#"{"format": 99, "new": 1}"#).err().unwrap();
        assert!(error.contains("it has format 99"), "{error}");
        let error = Report::parse(&format!(r#"{{"format": {FORMAT}}}"#))
            .err()
            .unwrap();
        assert!(error.contains("missing field"), "{error}");
    }

    #[test]
    fn a_side_with_flags_of_its_own_is_named_with_them() {
        let sides = [side("bare", "1"), side("other", "1")].join(",");
        let text = file(["--a", "--b"], &sides).unwrap();
        assert!(text.contains("flags: --a\nflags of other: --b\n"), "{text}");
        let text = file(["--a", "--a"], &sides).unwrap();
        assert!(!text.contains("flags of"), "{text}");
        // The figure must not pass for one of isotape as it is released.
        assert!(text.contains("isotape does not run so"), "{text}");
    }

    #[test]
    fn a_difference_is_printed_with_its_spread() {
        let text = text(SAME, [3e6, 3.2e6, 2.9e6], false);
        assert!(
            text.contains("overhead +1.000 ms (1.52x), spread 0.100 ms"),
            "{text}"
        );
        assert!(!text.contains("NOT VALID"), "{text}");
    }

    #[test]
    fn a_difference_within_the_spread_is_not_printed_as_a_result() {
        let text = text(SAME, [2.1e6, 2.0e6, 2.0e6], false);
        assert!(text.contains("no difference found"), "{text}");
        assert!(!text.contains("overhead"), "{text}");
    }

    #[test]
    fn a_difference_the_baseline_also_has_from_itself_is_not_a_result() {
        // All launches agree on +0.1 ms, but in one of them bare V8 was 0.2 ms off itself.
        let text = text([2e6, 2.3e6, 1.9e6], [2.1e6, 2.2e6, 2.0e6], false);
        assert!(
            text.contains("no difference found: it is within the spread of 0.200 ms"),
            "{text}"
        );
    }

    #[test]
    fn flags_cost_what_the_baseline_takes_longer_than_without_them() {
        let text = text_of([SAME, SAME, [1.5e6, 1.6e6, 1.4e6]], false);
        assert!(
            text.contains("isotape's flags cost +0.500 ms (1.33x), spread 0.010 ms"),
            "{text}"
        );
        let text = text_of([SAME, SAME, [2.5e6, 2.6e6, 2.4e6]], false);
        assert!(text.contains("isotape's flags cost -0.500 ms"), "{text}");
        assert!(!text.contains("do not do the same work"), "{text}");
    }

    #[test]
    fn a_baseline_that_differs_from_itself_gives_no_result() {
        let text = text([2.5e6, 2.6e6, 2.4e6], [3e6, 3.2e6, 2.9e6], false);
        assert!(text.contains("no result"), "{text}");
        assert!(!text.contains("isotape-core"), "{text}");
    }

    #[test]
    fn no_result_of_a_run_that_is_not_valid_says_so_too() {
        let text = text([2.5e6, 2.6e6, 2.4e6], [3e6, 3.2e6, 2.9e6], true);
        let line = text.lines().find(|line| line.contains("no result"));
        assert!(line.unwrap().ends_with("[NOT VALID]"), "{text}");
    }

    #[test]
    fn every_figure_of_a_run_that_is_not_valid_says_so() {
        let text = text(SAME, [3e6, 3.2e6, 2.9e6], true);
        let figures: Vec<_> = text.lines().filter(|line| line.contains(" ms")).collect();
        assert_eq!(figures.len(), 3);
        assert!(
            figures.iter().all(|line| line.contains("[NOT VALID]")),
            "{text}"
        );
    }
}
