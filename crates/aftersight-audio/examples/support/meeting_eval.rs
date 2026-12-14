//! The meeting detection eval (`evals/meetings/scenarios.json`): replays
//! each scripted signal timeline through [`MeetingStateMachine`] at one poll
//! per second and scores the meetings against the expected boundaries.
//! Shared by `examples/meeting_eval.rs` and the unit test that holds the
//! 95% bar.

#![allow(clippy::map_unwrap_or)] // Optional JSON arrays read as empty.

use std::collections::HashMap;
use std::path::Path;

use aftersight_audio::{
    BrowserUrl, MeetingApps, MeetingSignals, MeetingStateMachine, MeetingTimings,
    MeetingTransition, WindowSignal,
};

/// The scenarios file in the repository.
pub fn scenarios_path() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../evals/meetings/scenarios.json")
}

/// One scenario's result.
pub struct ScenarioResult {
    pub name: String,
    pub expected: Vec<(i64, i64)>,
    pub detected: Vec<(i64, i64)>,
    pub matched: usize,
}

/// Every scenario, and the totals.
pub struct Report {
    pub scenarios: Vec<ScenarioResult>,
    pub tolerance_s: i64,
}

impl Report {
    pub fn totals(&self) -> (usize, usize, usize) {
        self.scenarios.iter().fold((0, 0, 0), |(matched, detected, expected), result| {
            (
                matched + result.matched,
                detected + result.detected.len(),
                expected + result.expected.len(),
            )
        })
    }

    /// (precision, recall); 1.0 when there is nothing to find or nothing found.
    pub fn precision_recall(&self) -> (f64, f64) {
        let (matched, detected, expected) = self.totals();
        let ratio = |part: usize, whole: usize| {
            if whole == 0 {
                1.0
            } else {
                f64::from(u32::try_from(part).unwrap()) / f64::from(u32::try_from(whole).unwrap())
            }
        };
        (ratio(matched, detected), ratio(matched, expected))
    }
}

fn strings(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(|item| item.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

fn pairs(value: &serde_json::Value) -> Vec<(String, String)> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|pair| {
                    Some((pair[0].as_str()?.to_owned(), pair[1].as_str()?.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn signals(state: &serde_json::Value) -> MeetingSignals {
    MeetingSignals {
        frontmost: state["frontmost"].as_str().map(str::to_owned),
        running: strings(&state["running"]),
        mic_in_use_by_others: state["mic_in_use_by_others"].as_bool().unwrap_or(false),
        mic_users: strings(&state["mic_users"]),
        windows: pairs(&state["windows"])
            .into_iter()
            .map(|(bundle, title)| WindowSignal { bundle, title })
            .collect(),
        browser_urls: pairs(&state["urls"])
            .into_iter()
            .map(|(bundle, url)| BrowserUrl { bundle, url })
            .collect(),
    }
}

fn bounds(value: &serde_json::Value) -> Vec<(i64, i64)> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|pair| (pair[0].as_i64().unwrap(), pair[1].as_i64().unwrap()))
                .collect()
        })
        .unwrap_or_default()
}

/// Detected meetings, in seconds, for one scenario.
fn replay(
    scenario: &serde_json::Value,
    states: &HashMap<String, MeetingSignals>,
) -> Vec<(i64, i64)> {
    let mut machine = MeetingStateMachine::new(MeetingApps::builtin(), MeetingTimings::default());
    let duration = scenario["duration_s"].as_i64().expect("duration_s");
    let segments: Vec<(i64, i64, &MeetingSignals)> = scenario["segments"]
        .as_array()
        .expect("segments")
        .iter()
        .map(|segment| {
            let state = segment["state"].as_str().expect("state");
            (
                segment["from"].as_i64().expect("from"),
                segment["to"].as_i64().expect("to"),
                states.get(state).unwrap_or_else(|| panic!("unknown state {state}")),
            )
        })
        .collect();
    let manual: Vec<(i64, String)> = scenario["manual"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    (item["at"].as_i64().unwrap(), item["action"].as_str().unwrap().to_owned())
                })
                .collect()
        })
        .unwrap_or_default();
    let quiet = MeetingSignals::default();
    let mut started = None;
    let mut out = Vec::new();
    for second in 0..=duration + 120 {
        let now = second * 1_000;
        let mut transitions = Vec::new();
        for (_, action) in manual.iter().filter(|(at, _)| *at == second) {
            transitions.extend(match action.as_str() {
                "start" => machine.manual_start(now, None),
                "stop" => machine.manual_stop(now),
                other => panic!("unknown manual action {other}"),
            });
        }
        let current = segments
            .iter()
            .find(|(from, to, _)| (*from..*to).contains(&second))
            .map_or(&quiet, |(_, _, state)| *state);
        transitions.extend(machine.observe(now, current));
        for transition in transitions {
            match transition {
                MeetingTransition::Started { started_at, .. } => started = Some(started_at / 1_000),
                MeetingTransition::Ended { ended_at, .. } => {
                    out.push((started.take().expect("a start before an end"), ended_at / 1_000));
                }
                MeetingTransition::Paused { .. } | MeetingTransition::Resumed { .. } => {}
            }
        }
    }
    out
}

/// One-to-one matches with both boundaries within `tolerance` seconds.
fn matches(expected: &[(i64, i64)], detected: &[(i64, i64)], tolerance: i64) -> usize {
    let mut used = vec![false; detected.len()];
    let mut matched = 0;
    for &(start, end) in expected {
        let hit = detected.iter().enumerate().position(|(index, &(found_start, found_end))| {
            !used[index]
                && (found_start - start).abs() <= tolerance
                && (found_end - end).abs() <= tolerance
        });
        if let Some(index) = hit {
            used[index] = true;
            matched += 1;
        }
    }
    matched
}

/// Runs every scenario in `path`.
pub fn run(path: &Path) -> Report {
    let text = std::fs::read(path).expect("scenarios file");
    let doc: serde_json::Value = serde_json::from_slice(&text).expect("scenarios json");
    let tolerance_s = doc["tolerance_s"].as_i64().expect("tolerance_s");
    let states: HashMap<String, MeetingSignals> = doc["states"]
        .as_object()
        .expect("states")
        .iter()
        .map(|(name, state)| (name.clone(), signals(state)))
        .collect();
    let scenarios = doc["scenarios"]
        .as_array()
        .expect("scenarios")
        .iter()
        .map(|scenario| {
            let expected = bounds(&scenario["expected"]);
            let detected = replay(scenario, &states);
            let matched = matches(&expected, &detected, tolerance_s);
            ScenarioResult {
                name: scenario["name"].as_str().expect("name").to_owned(),
                expected,
                detected,
                matched,
            }
        })
        .collect();
    Report { scenarios, tolerance_s }
}

/// Prints one line per scenario and the totals.
pub fn print(report: &Report) {
    println!("{:<28} {:<26} {:<26} result", "scenario", "expected (s)", "detected (s)");
    for result in &report.scenarios {
        let ok = result.matched == result.expected.len() && result.matched == result.detected.len();
        println!(
            "{:<28} {:<26} {:<26} {}",
            result.name,
            format!("{:?}", result.expected),
            format!("{:?}", result.detected),
            if ok { "ok" } else { "MISS" }
        );
    }
    let (matched, detected, expected) = report.totals();
    let (precision, recall) = report.precision_recall();
    println!(
        "{} scenarios; {matched} of {expected} expected meetings matched, {detected} detected; \
         boundary tolerance {} s; precision {:.1}%, recall {:.1}%",
        report.scenarios.len(),
        report.tolerance_s,
        precision * 100.0,
        recall * 100.0
    );
}
