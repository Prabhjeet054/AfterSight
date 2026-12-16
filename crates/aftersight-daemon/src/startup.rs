//! Start order (Phase 1 Prompt 23).
//!
//! keys -> database (migrations) -> model store verification -> governor ->
//! screen pipeline -> audio -> meeting detector -> semantic indexer -> LLM ->
//! API.
//!
//! Keys, the database and the API are required: the daemon does not run
//! without them (Phase 0 behaviour, recorded for `aftersight doctor`). The
//! screen pipeline starts whenever capture is enabled, before any Phase 1
//! component, so none of them can hold it back. Every Phase 1 component is
//! optional: its failure is recorded, its health section says why, and the
//! next phase starts. A Phase 1 failure never stops screen capture.

/// One start phase, in [`startup_plan`] order.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum StartPhase {
    /// The master key from the keychain, and the keys derived from it.
    Keys,
    /// The capture database, opened and migrated, and `secrets.db`.
    Database,
    /// The signed model manifest and the installed models' hashes.
    ModelStore,
    /// The ML governor.
    Governor,
    /// Screen capture (unchanged from Phase 0).
    Screen,
    /// Audio capture, when enabled, consented, permitted, and not stopped by
    /// a crash loop.
    Audio,
    /// The meeting detector, with audio.
    MeetingDetector,
    /// The semantic indexer.
    Indexer,
    /// The local LLM provider, when `llm.enabled`.
    Llm,
    /// The local API.
    Api,
}

impl StartPhase {
    /// The daemon cannot run without it.
    #[must_use]
    pub const fn required(self) -> bool {
        matches!(self, Self::Keys | Self::Database | Self::Screen | Self::Api)
    }

    /// A short name for logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keys => "keys",
            Self::Database => "database",
            Self::ModelStore => "model_store",
            Self::Governor => "governor",
            Self::Screen => "screen",
            Self::Audio => "audio",
            Self::MeetingDetector => "meeting_detector",
            Self::Indexer => "indexer",
            Self::Llm => "llm",
            Self::Api => "api",
        }
    }
}

/// The start order.
#[must_use]
pub const fn startup_plan() -> [StartPhase; 10] {
    [
        StartPhase::Keys,
        StartPhase::Database,
        StartPhase::ModelStore,
        StartPhase::Governor,
        StartPhase::Screen,
        StartPhase::Audio,
        StartPhase::MeetingDetector,
        StartPhase::Indexer,
        StartPhase::Llm,
        StartPhase::Api,
    ]
}

/// What happened to a phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PhaseOutcome {
    /// It started.
    Started,
    /// It was not wanted (off in settings, not consented).
    Skipped,
    /// It failed. For an optional phase that component is degraded and
    /// start continues.
    Failed,
}

/// Records the start, phase by phase, and holds the order: a phase entered
/// out of order is a bug, caught in debug builds and tests.
#[derive(Debug, Default)]
pub struct Boot {
    done: Vec<(StartPhase, PhaseOutcome)>,
}

impl Boot {
    /// No phase yet.
    #[must_use]
    pub const fn new() -> Self {
        Self { done: Vec::new() }
    }

    /// Records `phase`'s outcome. Returns whether start may go on: false
    /// only when a required phase failed.
    pub fn record(&mut self, phase: StartPhase, outcome: PhaseOutcome) -> bool {
        debug_assert!(
            self.done.last().is_none_or(|(last, _)| *last < phase),
            "start phase {} out of order",
            phase.as_str()
        );
        match outcome {
            PhaseOutcome::Started => tracing::info!(phase = phase.as_str(), "started"),
            PhaseOutcome::Skipped => tracing::info!(phase = phase.as_str(), "not started"),
            PhaseOutcome::Failed if phase.required() => {
                tracing::error!(phase = phase.as_str(), "failed; the daemon stops");
            }
            PhaseOutcome::Failed => {
                tracing::warn!(phase = phase.as_str(), "failed; that component is degraded");
            }
        }
        self.done.push((phase, outcome));
        outcome != PhaseOutcome::Failed || !phase.required()
    }

    /// Phases recorded so far, in order.
    #[must_use]
    pub fn phases(&self) -> &[(StartPhase, PhaseOutcome)] {
        &self.done
    }
}

#[cfg(test)]
mod tests {
    use super::{startup_plan, Boot, PhaseOutcome, StartPhase};

    #[test]
    fn the_order_is_keys_database_models_governor_screen_audio_meetings_index_llm_api() {
        let plan = startup_plan();
        let mut sorted = plan;
        sorted.sort();
        assert_eq!(plan, sorted, "the enum order is the start order");
        assert_eq!(plan.first(), Some(&StartPhase::Keys));
        assert_eq!(plan.last(), Some(&StartPhase::Api));
        let at = |phase| plan.iter().position(|p| *p == phase).expect("in plan");
        assert!(at(StartPhase::Screen) < at(StartPhase::Audio), "screen before any audio");
        assert!(at(StartPhase::ModelStore) < at(StartPhase::Audio));
        assert!(at(StartPhase::Governor) < at(StartPhase::Indexer));
    }

    #[test]
    fn only_keys_database_screen_and_api_are_required() {
        let required: Vec<StartPhase> =
            startup_plan().into_iter().filter(|phase| phase.required()).collect();
        assert_eq!(
            required,
            [StartPhase::Keys, StartPhase::Database, StartPhase::Screen, StartPhase::Api]
        );
    }

    #[test]
    fn a_phase_one_failure_degrades_only_that_component() {
        let mut boot = Boot::new();
        for phase in startup_plan() {
            let outcome = match phase {
                StartPhase::ModelStore | StartPhase::Audio | StartPhase::Indexer => {
                    PhaseOutcome::Failed
                }
                StartPhase::MeetingDetector | StartPhase::Llm => PhaseOutcome::Skipped,
                _ => PhaseOutcome::Started,
            };
            assert!(boot.record(phase, outcome), "{phase:?} must not stop the start");
        }
        assert_eq!(boot.phases().len(), startup_plan().len());
        assert!(boot
            .phases()
            .iter()
            .any(|(phase, outcome)| *phase == StartPhase::Screen
                && *outcome == PhaseOutcome::Started));
        let mut failed = Boot::new();
        assert!(failed.record(StartPhase::Keys, PhaseOutcome::Started));
        assert!(!failed.record(StartPhase::Database, PhaseOutcome::Failed), "required");
    }

    #[test]
    #[should_panic(expected = "out of order")]
    #[cfg(debug_assertions)]
    fn a_phase_out_of_order_is_a_bug() {
        let mut boot = Boot::new();
        boot.record(StartPhase::Audio, PhaseOutcome::Started);
        boot.record(StartPhase::Screen, PhaseOutcome::Started);
    }
}
