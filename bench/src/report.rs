//! What is kept of a run, and how it is read.

use std::fmt::{self, Write};

use serde::{Deserialize, Serialize};

use crate::MOST_THROWN_AWAY;
use crate::driver::{self, BARE_AGAIN, Plan, RESULT_AGAIN};
use crate::engine::Identity;
use crate::machine::{Load, Machine, OTHERS_LIMIT, Others};
use crate::stats::{Comparison, median};
use crate::sys;

/// One file in `bench/results`. The overheads are not in it: they follow from the samples.
/// The numbered examples use invented numbers. Tests read them back and check every field.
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
    /// In the order of the V8 identities in the build.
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

impl Side {
    pub fn for_measurement(sides: &[driver::Side]) -> Vec<Self> {
        sides
            .iter()
            .map(|side| Self {
                name: side.name.into(),
                base: side.base.map(|name| {
                    sides
                        .iter()
                        .position(|s| s.base.is_none() && s.name == name)
                        .expect("each comparison has a baseline")
                }),
                launches: Vec::new(),
            })
            .collect()
    }

    fn is_control(&self) -> bool {
        self.name == BARE_AGAIN.name || self.name == RESULT_AGAIN.name
    }
}

/// Format 4 knew only the first control. Format 6 requires one per baseline.
pub const FORMAT: u32 = 6;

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
        if !matches!(format, 4 | FORMAT) {
            return Err(format!(
                "it has format {format}, and this version reads 4 and {FORMAT}. Use the harness of the \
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
                    && (format == 4 || scenario.matches_plan(&report.plan, launches))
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
                if !scenario.controls_match(format, &build.v8) {
                    return Err(format!(
                        "{} has missing or mismatched controls or V8 identities: {}",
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
            let sides = build.scenarios.first().map_or(&[][..], |one| &one.sides);
            let first = sides
                .iter()
                .position(|side| side.base.is_none())
                .unwrap_or(0);
            let Some(baseline) = build.v8.get(first) else {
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
            for scenario in &build.scenarios {
                let same_flags: Vec<_> = scenario
                    .sides
                    .iter()
                    .zip(&build.v8)
                    .map(|(side, v8)| {
                        side.base
                            .is_none_or(|base| v8.flags == build.v8[base].flags)
                    })
                    .collect();
                scenario.write(f, &same_flags, !self.not_valid_because.is_empty())?;
            }
        }
        Ok(())
    }
}

impl Measured {
    /// Format 6 takes two rounds per side. Only first-run starts a process for each sample.
    fn matches_plan(&self, plan: &Plan, launches: usize) -> bool {
        let per_turn = if self.id == "first-run" {
            plan.processes_per_turn
        } else {
            plan.per_turn
        };
        launches == plan.launches
            && per_turn > 0
            && per_turn.checked_mul(2 * driver::SIDES.len()) == Some(self.samples_per_launch)
    }

    /// Check the recorded links before using one engine's samples to judge another.
    fn controls_match(&self, format: u32, v8: &[Identity]) -> bool {
        let sides = &self.sides;
        // Unique known names then guarantee the full set, even if a whole group went missing.
        if format == FORMAT && sides.len() != driver::SIDES.len() {
            return false;
        }
        let mut common = None;
        for (index, side) in sides.iter().enumerate() {
            let Some(known) = driver::SIDES.iter().find(|s| s.name == side.name) else {
                // Older files can have other comparisons, but only the original bare control.
                if format == 4 {
                    continue;
                }
                return false;
            };
            if sides[..index].iter().any(|s| s.name == side.name)
                || side.base.map(|i| sides[i].name.as_str()) != known.base
            {
                return false;
            }
            if format == 4 && side.name == RESULT_AGAIN.name {
                return false;
            }
            // Both baselines use the same V8. Only the default-flags engine changes
            // flags and may therefore have a different cache tag.
            let identity = &v8[index];
            if side.name == driver::DEFAULT_FLAGS.name {
                let Some(base) = side.base.map(|i| &v8[i]) else {
                    return false;
                };
                if identity.flags == base.flags
                    || identity.version != base.version
                    || identity.heap_ceiling != base.heap_ceiling
                {
                    return false;
                }
            } else if *common.get_or_insert(identity) != identity {
                return false;
            }
        }
        true
    }

    /// `same_flags` compares each side with its own baseline.
    fn write(
        &self,
        f: &mut fmt::Formatter<'_>,
        same_flags: &[bool],
        not_valid: bool,
    ) -> fmt::Result {
        let mark = if not_valid { "  [NOT VALID]" } else { "" };
        let Some(baseline) = self.sides.iter().find(|side| side.base.is_none()) else {
            return writeln!(f, "\n  {}: no baseline in this file", self.title);
        };
        let unit = Unit::fitting(median(&baseline.launches));
        let line = |name: &str, value: f64, rest: &str| {
            let mut line = format!("    {name:<24}{:>12}", unit.show(value));
            if !rest.is_empty() {
                let _ = write!(line, "   {rest}");
            }
            line + mark
        };
        writeln!(f, "\n  {}", self.title)?;
        for (base, baseline) in self
            .sides
            .iter()
            .enumerate()
            .filter(|(_, s)| s.base.is_none())
        {
            writeln!(
                f,
                "{}",
                line(&baseline.name, median(&baseline.launches), "")
            )?;
            let group = || {
                self.sides
                    .iter()
                    .zip(same_flags)
                    .filter(|(side, _)| side.base == Some(base))
            };
            let Some((again, _)) = group().find(|(side, _)| side.is_control()) else {
                let reason = format!("no result: {} was not repeated", baseline.name);
                for (side, _) in group() {
                    writeln!(f, "{}", line(&side.name, median(&side.launches), &reason))?;
                }
                continue;
            };
            let noise = Comparison::new(&baseline.launches, &again.launches);
            if noise.is_larger_than_spread() {
                writeln!(
                    f,
                    "    no result: {} measured twice differs from itself by {}{mark}",
                    baseline.name,
                    unit.show(noise.overhead.abs())
                )?;
                continue;
            }
            for (side, same_flags) in group().filter(|(side, _)| !side.is_control()) {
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
            r#"{{"format": 4, "not_valid_because": [], "started": "", "commit": "",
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
    fn a_missing_result_control_cannot_borrow_the_bare_repeat() {
        let mut report = Report::parse(EXAMPLE).unwrap();
        let build = &mut report.builds[0];
        build.v8.extend([build.v8[0].clone(), build.v8[0].clone()]);
        let sides = &mut build.scenarios[0].sides;
        for (name, base, median) in [
            ("bare V8 to its result", None, 4e6),
            ("isotape from Node", Some(4), 6e6),
        ] {
            sides.push(Side {
                name: name.into(),
                base,
                launches: vec![median; 3],
            });
        }
        let old = serde_json::to_string(&report).unwrap();
        let text = Report::parse(&old).unwrap().to_string();
        assert!(text.contains("overhead +1.000 ms (1.20x)"), "{text}");
        let node = text
            .lines()
            .find(|line| line.contains("isotape from Node"))
            .unwrap();
        assert!(
            node.contains("6.000 ms") && node.ends_with("[NOT VALID]"),
            "{text}"
        );
        assert!(
            text.contains("no result: bare V8 to its result was not repeated"),
            "{text}"
        );
        assert!(!text.contains("overhead +2.000 ms"), "{text}");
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
                ("bare V8 to its result again", Some(2), 4e6),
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
                self.0.write(f, &[true; 5], false)
            }
        }
        let text = Shown(measured).to_string();
        let lines: Vec<_> = text.lines().collect();
        assert!(lines[3].ends_with("4.000 ms"), "{text}");
        assert!(lines[4].contains("overhead +2.000 ms (1.50x)"), "{text}");
    }

    const EXAMPLE: &str = include_str!("format-4.json");
    const CURRENT: &str = include_str!("format-6.json");

    #[test]
    fn the_recorded_engines_match_the_driver_and_have_separate_spreads() {
        let report = Report::parse(CURRENT).unwrap();
        assert_eq!(report.format, FORMAT);
        assert_eq!(
            serde_json::to_string_pretty(&report).unwrap() + "\n",
            CURRENT
        );
        let recorded = &report.builds[0].scenarios[0].sides;
        let planned = Side::for_measurement(driver::SIDES);
        assert_eq!(planned.len(), recorded.len());
        for side in planned {
            let saved = recorded.iter().find(|s| s.name == side.name).unwrap();
            assert_eq!(
                saved.base.map(|i| recorded[i].name.as_str()),
                side.base.map(|i| driver::SIDES[i].name)
            );
        }
        let text = report.to_string();
        assert!(
            text.contains("overhead +2.000 ms (1.50x), spread 0.200 ms"),
            "{text}"
        );
        assert!(
            text.contains("overhead +1.000 ms (1.20x), spread 0.010 ms"),
            "{text}"
        );
        assert!(
            text.contains("isotape's flags cost +0.500 ms (1.11x), spread 0.010 ms"),
            "{text}"
        );
        assert!(!text.contains("again"), "{text}");
    }

    #[test]
    fn one_noisy_launch_only_widens_the_spread_of_its_group() {
        let mut report = Report::parse(CURRENT).unwrap();
        let sides = &mut report.builds[0].scenarios[0].sides;
        // Node is consistently 0.1 ms above the result baseline. Its control strays by 0.2 ms.
        sides[6].launches.fill(4.1e6);
        let text = report.to_string();
        assert!(
            text.contains("no difference found: it is within the spread of 0.200 ms"),
            "{text}"
        );
        assert!(
            text.contains("overhead +1.000 ms (1.20x), spread 0.010 ms"),
            "{text}"
        );
        // And in the other direction, a large excursion of the bare repeat cannot mask Node.
        let sides = &mut report.builds[0].scenarios[0].sides;
        sides[1].launches = vec![5e6, 8e6, 4.99e6];
        sides[5].launches.fill(4e6);
        let text = report.to_string();
        assert!(text.contains("overhead +0.100 ms"), "{text}");
        assert!(
            text.contains("no difference found: it is within the spread of 2.990 ms"),
            "{text}"
        );
    }

    #[test]
    fn a_failed_control_only_suppresses_its_own_comparisons() {
        for (control, reason, kept, lost) in [
            (
                5,
                "bare V8 to its result",
                "isotape-core",
                "isotape from Node",
            ),
            (1, "bare V8", "isotape from Node", "isotape-core"),
        ] {
            let mut report = Report::parse(CURRENT).unwrap();
            let sides = &mut report.builds[0].scenarios[0].sides;
            sides[control].launches.fill(7e6);
            let text = report.to_string();
            assert!(
                text.contains(&format!(
                    "no result: {reason} measured twice differs from itself"
                )),
                "{text}"
            );
            assert!(
                text.lines()
                    .any(|line| line.contains(kept) && line.contains("overhead")),
                "{text}"
            );
            assert!(!text.contains(lost), "{text}");
            assert_eq!(text.contains("isotape's flags cost"), control == 5);
            assert!(
                text.lines()
                    .filter(|line| line.contains(" ms"))
                    .all(|line| line.ends_with("[NOT VALID]")),
                "{text}"
            );
        }
    }

    #[test]
    fn moving_sides_keeps_each_engine_with_its_own_control() {
        let mut report = Report::parse(CURRENT).unwrap();
        let build = &mut report.builds[0];
        let scenario = &mut build.scenarios[0];
        let order = [3, 6, 1, 4, 0, 2, 5];
        let moved = order.map(|i| {
            *driver::SIDES
                .iter()
                .find(|s| s.name == scenario.sides[i].name)
                .unwrap()
        });
        let mut sides = Side::for_measurement(&moved);
        for (side, old) in sides.iter_mut().zip(order) {
            side.launches = scenario.sides[old].launches.clone();
        }
        scenario.sides = sides;
        build.v8 = order.map(|i| build.v8[i].clone()).into();
        let saved = serde_json::to_string(&report).unwrap();
        let text = Report::parse(&saved).unwrap().to_string();
        assert!(
            text.contains("overhead +2.000 ms (1.50x), spread 0.200 ms"),
            "{text}"
        );
        assert!(text.contains("isotape's flags cost +0.500 ms"), "{text}");
        assert!(text.contains("flags of bare V8, default flags:"), "{text}");
    }

    #[test]
    fn moving_the_labels_without_the_v8_identities_cannot_make_node_a_flags_comparison() {
        let mut report = Report::parse(CURRENT).unwrap();
        report.builds[0].scenarios[0].sides.swap(3, 6);
        let file = serde_json::to_string(&report).unwrap();
        assert!(Report::parse(&file).is_err(), "{report}");
    }

    #[test]
    fn format_six_needs_the_whole_set_of_sides() {
        for keep in [4, 6] {
            let mut report = Report::parse(CURRENT).unwrap();
            let build = &mut report.builds[0];
            build.v8.truncate(keep);
            build.scenarios[0].sides.truncate(keep);
            assert!(Report::parse(&serde_json::to_string(&report).unwrap()).is_err());
        }
    }

    #[test]
    fn one_build_cannot_mix_v8_identities_even_between_groups() {
        for damage in ["version", "heap", "flags", "tag"] {
            let mut report = Report::parse(CURRENT).unwrap();
            let v8 = &mut report.builds[0].v8;
            match damage {
                "version" => v8[3].version = "2.0".into(),
                "heap" => v8[3].heap_ceiling /= 2,
                "flags" => {
                    let defaults = v8[3].clone();
                    v8[4..].fill(defaults);
                }
                "tag" => {
                    for identity in &mut v8[4..] {
                        identity.cache_tag += 1;
                    }
                }
                _ => unreachable!(),
            }
            let file = serde_json::to_string(&report).unwrap();
            assert!(Report::parse(&file).is_err(), "{damage}");
        }
    }

    #[test]
    fn format_six_needs_all_the_planned_launches_and_samples() {
        let mut report = Report::parse(CURRENT).unwrap();
        let scenario = &mut report.builds[0].scenarios[0];
        scenario.id = "first-run".into();
        scenario.samples_per_launch = 28;
        let reload = |report: &Report| Report::parse(&serde_json::to_string(report).unwrap());
        assert!(reload(&report).is_ok());
        report.builds[0].scenarios[0].samples_per_launch = 24;
        assert!(reload(&report).is_err());
        let scenario = &mut report.builds[0].scenarios[0];
        scenario.samples_per_launch = 28;
        for side in &mut scenario.sides {
            side.launches.truncate(1);
        }
        assert!(reload(&report).is_err());
    }

    #[test]
    fn missing_duplicate_or_misdirected_controls_are_refused() {
        for damage in ["missing", "duplicate", "name", "base", "client", "identity"] {
            let mut report = Report::parse(CURRENT).unwrap();
            let build = &mut report.builds[0];
            let sides = &mut build.scenarios[0].sides;
            match damage {
                "missing" => {
                    sides.remove(5);
                    build.v8.remove(5);
                }
                "duplicate" => {
                    sides[6].name = sides[5].name.clone();
                }
                "name" => sides[5].name = "other".into(),
                "base" => sides[5].base = Some(0),
                "client" => sides[6].base = Some(0),
                "identity" => build.v8[5].cache_tag += 1,
                _ => unreachable!(),
            }
            let file = serde_json::to_string(&report).unwrap();
            assert!(Report::parse(&file).is_err(), "{damage}");
        }
    }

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
        let error = Report::parse(r#"{"format": 5, "left_out": []}"#)
            .err()
            .unwrap();
        assert!(error.contains("it has format 5"), "{error}");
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
