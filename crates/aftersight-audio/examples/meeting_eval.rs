//! Meeting detection eval: replays `evals/meetings/scenarios.json` through
//! the meeting state machine and prints each scenario's boundaries.
//!
//! `cargo run -p aftersight-audio --example meeting_eval [scenarios.json]`
//!
//! Exits non-zero when boundary precision or recall is under 95%.

#[path = "support/meeting_eval.rs"]
mod meeting_eval;

fn main() {
    let path = std::env::args_os()
        .nth(1)
        .map_or_else(meeting_eval::scenarios_path, std::path::PathBuf::from);
    let report = meeting_eval::run(&path);
    meeting_eval::print(&report);
    let (precision, recall) = report.precision_recall();
    if precision < 0.95 || recall < 0.95 {
        std::process::exit(1);
    }
}
