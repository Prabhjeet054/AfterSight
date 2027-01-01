//! Lens host tests (P2-15). Components are written in the component text
//! format: a "libc" core module owns the memory and `realloc`, imports under
//! test are lowered with `canon lower`, and `handle` is lifted with the
//! world's exact signature, so these are real components wasmtime type-checks
//! against the WIT, not mocks of the runtime.
//!
//! A lens body checks each host answer itself and executes `unreachable` on
//! a surprise, so a passing check is a run with outcome `ok`.

use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aftersight_config::LensSettings;
use aftersight_core::{LensId, Metrics, TestClock};
use aftersight_crypto::{derive_key, wrap_lens_key, KeyClass, LensKey, MasterKey};
use aftersight_db::{
    CaptureDb, LensRegistration, LensRunOutcome, LensRunTally, LensRunWrite, NopMediaCleanup,
    WriterSecrets, LENS_QUARANTINE_AFTER,
};
use aftersight_governor::{
    Cost, FixedInputs, Governor, GovernorConfig, GovernorSources, WorkClass,
};

use crate::wit::{Error, LensEvent, Schedule, SourceRef};
use crate::{
    CacheOutcome, Capability, CapabilityError, ComponentCache, DbRunRecorder, EgressCall,
    EgressReply, GrantedCaps, LensCtx, LensEngine, LensError, LensLimits, LensRuntime,
    LensServices, LoadedLens, NoServices, PreparedSuggestion, RunRecorder, RunReport,
    MAX_WALL_TIMEOUT, STORAGE_QUOTA, SUGGESTIONS_PER_RUN_MAX,
};

pub(super) const NOW_MS: i64 = 1_700_000_123_456;

// ---------------------------------------------------------------- fixtures

/// Pieces of one test component.
#[derive(Default)]
pub(super) struct Wat<'a> {
    /// Component-level imports and their `canon lower`s.
    pub(super) imports: &'a str,
    /// Imports of the main core module (from instance "host").
    pub(super) core_imports: &'a str,
    /// Exports of the "host" core instance.
    pub(super) host: &'a str,
    /// Data segments in the libc memory.
    pub(super) data: &'a str,
    /// The body of the core `handle` function. Params: `$disc` (event case),
    /// `$p1` (i64 payload), `$p2`..`$p4`; locals `$n` (i32) and `$x` (i64).
    pub(super) body: &'a str,
}

fn wat(parts: &Wat<'_>) -> String {
    let Wat { imports, core_imports, host, data, body } = parts;
    format!(
        r#"(component
  (core module $libc
    (memory (export "memory") 4)
    (global $bump (mut i32) (i32.const 131072))
    (func (export "realloc") (param i32 i32 i32 i32) (result i32)
      (local $p i32)
      (local.set $p
        (i32.and
          (i32.add (global.get $bump) (i32.sub (local.get 2) (i32.const 1)))
          (i32.sub (i32.const 0) (local.get 2))))
      (global.set $bump (i32.add (local.get $p) (local.get 3)))
      (local.get $p))
    (data (i32.const 100) "k")
    (data (i32.const 200) "secret text")
    {data}
  )
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $mem))
  (alias core export $libc "realloc" (core func $realloc))
  {imports}
  (core module $m
    (import "libc" "memory" (memory 0))
    {core_imports}
    (global $runs (mut i32) (i32.const 0))
    (func (export "handle")
      (param $disc i32) (param $p1 i64) (param $p2 i32) (param $p3 i32) (param $p4 i32)
      (result i32)
      (local $n i32) (local $x i64)
      {body}
      (i32.const 1024))
  )
  (core instance $i (instantiate $m
    (with "libc" (instance $libc))
    (with "host" (instance {host}))))
  (type $schedule-def (enum "daily" "hourly"))
  (export $schedule "schedule" (type $schedule-def))
  (type $manual-def (record (field "command" string) (field "args" (list string))))
  (export $manual "manual-invocation" (type $manual-def))
  (type $event-def (variant
    (case "meeting-ended" s64)
    (case "episode-ended" s64)
    (case "schedule-tick" $schedule)
    (case "manual" $manual)))
  (export $event "lens-event" (type $event-def))
  (alias core export $i "handle" (core func $handle-core))
  (func $handle (param "event" $event) (result (result (error string)))
    (canon lift (core func $handle-core) (memory $mem) (realloc $realloc)))
  (export "handle" (func $handle))
)"#
    )
}

pub(super) fn bytes(parts: &Wat<'_>) -> Vec<u8> {
    wat::parse_str(wat(parts)).expect("test component parses")
}

fn body(body: &str) -> Vec<u8> {
    bytes(&Wat { body, ..Wat::default() })
}

const SOURCE_REF: &str = r#"
    (type $sr-def (variant (case "frame" s64) (case "transcript" s64) (case "entity" s64) (case "episode" s64)))
    (export "source-ref" (type $sr (eq $sr-def)))"#;

const ERROR: &str = r#"
    (type $err-def (enum "not-granted" "invalid-input" "too-large" "quota-exceeded" "rate-limited" "unavailable" "deadline"))
    (export "error" (type $err (eq $err-def)))"#;

const LOWER: &str = "(memory $mem) (realloc $realloc)";

pub(super) fn storage_import() -> String {
    format!(
        r#"(import "aftersight:lens/storage@0.1.0" (instance $storage
    {SOURCE_REF}
    {ERROR}
    (export "put" (func (param "key" string) (param "value" (list u8)) (param "sources" (list $sr))
      (result (result (error $err)))))))
  (alias export $storage "put" (func $storage.put))
  (core func $put (canon lower (func $storage.put) {LOWER}))"#
    )
}

pub(super) fn suggest_import() -> String {
    format!(
        r#"(import "aftersight:lens/suggest@0.1.0" (instance $suggest
    {SOURCE_REF}
    (type $draft-def (record (field "title" string) (field "body" string) (field "sources" (list $sr))))
    (export "suggestion-draft" (type $draft (eq $draft-def)))
    {ERROR}
    (export "emit" (func (param "draft" $draft) (result (result s64 (error $err)))))))
  (alias export $suggest "emit" (func $suggest.emit))
  (core func $emit (canon lower (func $suggest.emit) {LOWER}))"#
    )
}

pub(super) fn egress_import() -> String {
    format!(
        r#"(import "aftersight:lens/egress@0.1.0" (instance $egress
    {ERROR}
    (type $method-def (enum "get" "post" "put" "patch" "delete"))
    (export "method" (type $method (eq $method-def)))
    (type $header-def (record (field "name" string) (field "value" string)))
    (export "header" (type $header (eq $header-def)))
    (type $response-def (record (field "status" u16) (field "headers" (list $header)) (field "body" string) (field "untrusted" bool)))
    (export "response" (type $response (eq $response-def)))
    (export "request" (func (param "host" string) (param "method" $method) (param "path" string)
      (param "headers" (list $header)) (param "body" (option string))
      (result (result $response (error $err)))))))
  (alias export $egress "request" (func $egress.request))
  (core func $request (canon lower (func $egress.request) {LOWER}))"#
    )
}

const CLOCK_IMPORT: &str = r#"(import "aftersight:lens/clock@0.1.0" (instance $clock
    (export "now-coarse" (func (result u64)))))
  (alias export $clock "now-coarse" (func $clock.now))
  (core func $now (canon lower (func $clock.now)))"#;

const RANDOM_IMPORT: &str = r#"(import "wasi:random/random@0.2.3" (instance $random
    (export "get-random-u64" (func (result u64)))
    (export "get-random-bytes" (func (param "len" u64) (result (list u8))))))
  (alias export $random "get-random-u64" (func $random.rand64))
  (core func $rand64 (canon lower (func $random.rand64)))
  (alias export $random "get-random-bytes" (func $random.randbytes))
  (core func $randbytes (canon lower (func $random.randbytes) (memory $mem) (realloc $realloc)))"#;

const LOG_IMPORT: &str = r#"(import "aftersight:lens/log@0.1.0" (instance $log
    (type $level-def (enum "debug" "info" "warn" "error"))
    (export "level" (type $level (eq $level-def)))
    (export "write" (func (param "level" $level) (param "message" string)))))
  (alias export $log "write" (func $log.log))
  (core func $log (canon lower (func $log.log) (memory $mem)))"#;

/// Traps unless the byte at `at` is `value`.
fn expect_byte(at: u32, value: u32) -> String {
    format!("(if (i32.ne (i32.load8_u (i32.const {at})) (i32.const {value})) (then unreachable))")
}

#[derive(Default)]
struct Recorder {
    rows: Mutex<Vec<LensRunWrite>>,
}

impl Recorder {
    fn rows(&self) -> Vec<LensRunWrite> {
        self.rows.lock().expect("rows").clone()
    }
}

/// Counts like the database: failures since the last `ok`, refusals neutral.
impl RunRecorder for Recorder {
    fn record(&self, run: LensRunWrite) -> Result<LensRunTally, LensError> {
        let mut rows = self.rows.lock().expect("rows");
        rows.push(run.clone());
        let failures = rows
            .iter()
            .rev()
            .take_while(|row| row.outcome != LensRunOutcome::Ok)
            .filter(|row| row.outcome.is_failure())
            .count();
        let failures = u32::try_from(failures).expect("small");
        Ok(LensRunTally {
            run_id: i64::try_from(rows.len()).expect("small"),
            consecutive_failures: failures,
            quarantined_now: run.outcome.is_failure() && failures == LENS_QUARANTINE_AFTER,
        })
    }
}

#[derive(Default)]
pub(super) struct Services {
    usage: u64,
    puts: Mutex<Vec<(String, usize, usize)>>,
    emitted: Mutex<Vec<PreparedSuggestion>>,
    egress: Mutex<Vec<String>>,
}

/// Frame 5's text, as the fake data source holds it.
const FRAME_FIVE: &str = "frame five text";

impl LensServices for Services {
    fn frame_text(&self, _ctx: &LensCtx<'_>, frame: i64) -> Result<Option<String>, Error> {
        Ok((frame == 5).then(|| FRAME_FIVE.to_owned()))
    }

    fn storage_usage(&self, _ctx: &LensCtx<'_>) -> Result<u64, Error> {
        Ok(self.usage)
    }

    fn storage_entry_len(&self, _ctx: &LensCtx<'_>, _key: &str) -> Result<Option<u64>, Error> {
        Ok(None)
    }

    fn storage_put(
        &self,
        _ctx: &LensCtx<'_>,
        key: &str,
        sealed: &[u8],
        sources: &[SourceRef],
    ) -> Result<(), Error> {
        self.puts.lock().expect("puts").push((key.to_owned(), sealed.len(), sources.len()));
        Ok(())
    }

    fn emit_suggestion(
        &self,
        _ctx: &LensCtx<'_>,
        suggestion: &PreparedSuggestion,
    ) -> Result<i64, Error> {
        self.emitted.lock().expect("emitted").push(suggestion.clone());
        Ok(42)
    }

    fn egress(&self, _ctx: &LensCtx<'_>, call: &EgressCall) -> Result<EgressReply, Error> {
        self.egress.lock().expect("egress").push(call.host.clone());
        Ok(EgressReply { status: 200, content_type: None, body: "ok".to_owned() })
    }
}

/// A lens key for lens 1, as the installer would create it.
pub(super) fn test_lens_key() -> LensKey {
    let master = MasterKey::generate().expect("rng");
    let root = derive_key(&master, KeyClass::LensRoot, b"").expect("lens root");
    wrap_lens_key(&root, LensId::from_raw(1)).expect("lens key").0
}

struct Rig {
    engine: LensEngine,
    governor: Arc<Governor>,
    recorder: Arc<Recorder>,
    services: Arc<Services>,
    runtime: LensRuntime,
}

pub(super) fn governor(max_ml_cores: u32) -> Arc<Governor> {
    let inputs = Arc::new(FixedInputs::new());
    let config = GovernorConfig { max_ml_cores, ..GovernorConfig::default() };
    Governor::new(config, GovernorSources::fixed(&inputs), Arc::new(Metrics::new()))
}

fn rig_with(services: Services, settings: &LensSettings, max_ml_cores: u32) -> Rig {
    rig_at(services, settings, max_ml_cores, NOW_MS)
}

fn rig_at(services: Services, settings: &LensSettings, max_ml_cores: u32, now_ms: i64) -> Rig {
    let engine = LensEngine::new().expect("engine");
    let governor = governor(max_ml_cores);
    let recorder = Arc::new(Recorder::default());
    let services = Arc::new(services);
    let runtime = LensRuntime::new(
        engine.clone(),
        Arc::clone(&governor),
        Arc::clone(&recorder) as Arc<dyn RunRecorder>,
        Arc::clone(&services) as Arc<dyn LensServices>,
        Arc::new(TestClock::new(now_ms)),
        settings,
    );
    Rig { engine, governor, recorder, services, runtime }
}

fn rig() -> Rig {
    rig_with(Services::default(), &LensSettings::default(), 2)
}

pub(super) fn caps(list: &[&str]) -> GrantedCaps {
    GrantedCaps::new(list.iter().map(|name| Capability::parse(name).expect("cap")), true)
        .expect("grantable")
}

impl Rig {
    fn load(&self, wasm: &[u8], caps: GrantedCaps, limits: LensLimits) -> LoadedLens {
        let component = self.engine.compile(wasm).expect("compiles");
        self.engine
            .load(LensId::from_raw(1), &component, caps, limits, false)
            .expect("loads")
            .with_name("Test Lens")
            .with_storage_key(test_lens_key())
    }

    fn run(&self, wasm: &[u8], caps: GrantedCaps, event: LensEvent) -> RunReport {
        let lens = self.load(wasm, caps, LensLimits::default());
        self.runtime.run(&lens, event)
    }
}

/// An event that needs no grant.
pub(super) fn manual() -> LensEvent {
    LensEvent::Manual(crate::wit::ManualInvocation { command: String::new(), args: Vec::new() })
}

pub(super) fn assert_ok(report: &RunReport) {
    assert_eq!(
        (report.outcome, report.error_code),
        (LensRunOutcome::Ok, None),
        "the lens's own checks failed: {report:?}"
    );
}

// ------------------------------------------------------------ the runtime

#[test]
fn a_run_records_fuel_memory_duration_and_outcome() {
    let rig = rig();
    let report = rig.run(&body("(drop (i32.const 1))"), GrantedCaps::default(), manual());
    assert_ok(&report);
    assert!(report.recorded);
    assert!(report.fuel_used > 0, "fuel is metered");
    assert_eq!(report.mem_peak, 4 * 65_536, "the libc memory");
    let rows = rig.recorder.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].lens_id, 1);
    assert_eq!(rows[0].trigger, "manual");
    assert_eq!(rows[0].started_at, NOW_MS);
    assert_eq!(rows[0].fuel_used, report.fuel_used);
    assert_eq!(rows[0].mem_peak, report.mem_peak);
}

#[test]
fn a_schedule_tick_runs_only_a_lens_granted_that_schedule() {
    let rig = rig();
    let wasm = body("(drop (i32.const 1))");
    for (tick, own, other) in [
        (Schedule::Daily, "schedule:daily", "schedule:hourly"),
        (Schedule::Hourly, "schedule:hourly", "schedule:daily"),
    ] {
        for grants in [GrantedCaps::default(), caps(&[other])] {
            let report = rig.run(&wasm, grants, LensEvent::ScheduleTick(tick));
            assert_eq!(report.error_code, Some("not_granted"), "{tick:?}");
            assert_eq!(report.fuel_used, 0, "no lens code ran");
            assert!(report.recorded, "the refusal is audited");
        }
        assert_ok(&rig.run(&wasm, caps(&[own]), LensEvent::ScheduleTick(tick)));
    }
}

#[test]
fn every_event_kind_reaches_handle_with_its_payload() {
    let rig = rig();
    // Traps unless the case and payload are what the host sent.
    let check = |disc: u32, payload: i64| {
        format!(
            "(if (i32.ne (local.get $disc) (i32.const {disc})) (then unreachable))
             (if (i64.ne (local.get $p1) (i64.const {payload})) (then unreachable))"
        )
    };
    let lens = |text: &str| rig.load(&body(text), GrantedCaps::default(), LensLimits::default());
    assert_ok(&rig.runtime.run(&lens(&check(0, 11)), LensEvent::MeetingEnded(11)));
    assert_ok(&rig.runtime.run(&lens(&check(1, 12)), LensEvent::EpisodeEnded(12)));
    let hourly = rig.load(&body(&check(2, 1)), caps(&["schedule:hourly"]), LensLimits::default());
    assert_ok(&rig.runtime.run(&hourly, LensEvent::ScheduleTick(Schedule::Hourly)));
    let manual = LensEvent::Manual(crate::wit::ManualInvocation {
        command: "digest".to_owned(),
        args: vec!["today".to_owned()],
    });
    // The command string's length is the second flattened payload slot.
    assert_ok(&rig.runtime.run(
        &lens(
            "(if (i32.ne (local.get $disc) (i32.const 3)) (then unreachable))
               (if (i32.ne (local.get $p2) (i32.const 6)) (then unreachable))",
        ),
        manual,
    ));
    let triggers: Vec<String> = rig.recorder.rows().into_iter().map(|row| row.trigger).collect();
    assert_eq!(triggers, ["meeting_ended", "episode_ended", "schedule_hourly", "manual"]);
}

#[test]
fn the_lens_error_text_is_counted_but_never_stored() {
    let rig = rig();
    let report = rig.run(
        &body(
            "(i32.store8 (i32.const 1024) (i32.const 1))
             (i32.store (i32.const 1028) (i32.const 200))
             (i32.store (i32.const 1032) (i32.const 11))
             (return (i32.const 1024))",
        ),
        GrantedCaps::default(),
        manual(),
    );
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Ok, Some("lens_error")));
    let rows = format!("{:?}", rig.recorder.rows());
    assert!(!rows.contains("secret"), "{rows}");
}

#[test]
fn a_runaway_loop_stops_on_fuel() {
    let rig = rig();
    let lens = rig.load(
        &body("(loop $l (br $l))"),
        GrantedCaps::default(),
        LensLimits::default().with_fuel(2_000_000),
    );
    let report = rig.runtime.run(&lens, manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Fuel, Some("fuel")));
    assert!(report.fuel_used >= 2_000_000);
}

#[test]
fn a_runaway_loop_stops_at_the_wall_clock_limit() {
    let rig = rig();
    let limits =
        LensLimits::default().with_fuel(u64::MAX / 2).with_wall_timeout(Duration::from_millis(200));
    let lens = rig.load(&body("(loop $l (br $l))"), GrantedCaps::default(), limits);
    let report = rig.runtime.run(&lens, manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Timeout, Some("wall_clock")));
    assert!(report.duration >= Duration::from_millis(200), "{:?}", report.duration);
    assert!(report.duration < Duration::from_secs(2), "{:?}", report.duration);
}

#[test]
fn the_wall_clock_limit_is_capped_at_thirty_seconds() {
    let limits = LensLimits::default().with_wall_timeout(Duration::from_secs(600));
    assert_eq!(limits.wall_timeout, MAX_WALL_TIMEOUT);
    assert_eq!(LensLimits::default().wall_timeout, Duration::from_secs(5));
    assert_eq!(LensLimits::default().memory_bytes, 64 * 1024 * 1024);
    let huge = LensLimits::default().with_memory_mb(100_000);
    assert_eq!(huge.memory_bytes, 512 * 1024 * 1024);
}

#[test]
fn memory_past_the_cap_stops_the_run_and_growth_within_it_is_measured() {
    let rig = rig();
    // 4 pages + 2000 pages (125 MiB) is over the 64 MiB default.
    let over =
        rig.run(&body("(drop (memory.grow (i32.const 2000)))"), GrantedCaps::default(), manual());
    assert_eq!((over.outcome, over.error_code), (LensRunOutcome::Memory, Some("memory_limit")));
    // A 200 MB allocation (3,200 pages) is trapped, not refused with -1.
    let big =
        rig.run(&body("(drop (memory.grow (i32.const 3200)))"), GrantedCaps::default(), manual());
    assert_eq!((big.outcome, big.error_code), (LensRunOutcome::Memory, Some("memory_limit")));
    assert!(big.mem_peak <= 64 * 1024 * 1024, "never grew past the cap: {}", big.mem_peak);
    let within = rig.run(
        &body("(if (i32.lt_s (memory.grow (i32.const 100)) (i32.const 0)) (then unreachable))"),
        GrantedCaps::default(),
        manual(),
    );
    assert_ok(&within);
    assert_eq!(within.mem_peak, 104 * 65_536);
}

#[test]
fn a_trap_is_recorded_with_its_code() {
    let rig = rig();
    let report = rig.run(&body("unreachable"), GrantedCaps::default(), manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Trap, Some("unreachable")));
    let oob = rig.run(
        &body("(drop (i32.load (i32.const 0x7fff_fff0)))"),
        GrantedCaps::default(),
        manual(),
    );
    assert_eq!((oob.outcome, oob.error_code), (LensRunOutcome::Trap, Some("memory_out_of_bounds")));
}

#[test]
fn each_run_gets_a_fresh_store() {
    let rig = rig();
    let lens = rig.load(
        &body(
            "(global.set $runs (i32.add (global.get $runs) (i32.const 1)))
             (if (i32.ne (global.get $runs) (i32.const 1)) (then unreachable))",
        ),
        GrantedCaps::default(),
        LensLimits::default(),
    );
    assert_ok(&rig.runtime.run(&lens, manual()));
    assert_ok(&rig.runtime.run(&lens, manual()));
}

#[test]
fn five_consecutive_failures_quarantine_the_lens() {
    let rig = rig();
    let lens = rig.load(&body("unreachable"), GrantedCaps::default(), LensLimits::default());
    for n in 1..=LENS_QUARANTINE_AFTER {
        let report = rig.runtime.run(&lens, manual());
        assert_eq!(report.outcome, LensRunOutcome::Trap);
        assert_eq!(report.quarantined, n == LENS_QUARANTINE_AFTER, "run {n}");
    }
    let after = rig.runtime.run(&lens, manual());
    assert_eq!((after.outcome, after.error_code), (LensRunOutcome::Refused, Some("quarantined")));
    assert!(!after.recorded);
    assert_eq!(rig.recorder.rows().len(), 5);
    assert!(lens.is_quarantined());
}

/// The database refuses every row: the local streak still quarantines.
struct Broken;

impl RunRecorder for Broken {
    fn record(&self, _run: LensRunWrite) -> Result<LensRunTally, LensError> {
        Err(LensError::Record)
    }
}

#[test]
fn quarantine_holds_even_when_runs_cannot_be_recorded() {
    let engine = LensEngine::new().expect("engine");
    let runtime = LensRuntime::new(
        engine.clone(),
        governor(2),
        Arc::new(Broken),
        Arc::new(NoServices),
        Arc::new(TestClock::new(NOW_MS)),
        &LensSettings::default(),
    );
    let component = engine.compile(&body("unreachable")).expect("compiles");
    let lens = engine
        .load(LensId::from_raw(3), &component, GrantedCaps::default(), LensLimits::default(), false)
        .expect("loads");
    for _ in 0..LENS_QUARANTINE_AFTER {
        let report = runtime.run(&lens, manual());
        assert!(!report.recorded);
    }
    assert!(lens.is_quarantined());
}

#[test]
fn an_ok_run_resets_the_failure_streak_and_refusals_do_not_count() {
    let settings = LensSettings { max_runs_per_hour: 9, ..LensSettings::default() };
    let rig = rig_with(Services::default(), &settings, 2);
    // Fails on meeting-ended, succeeds on anything else.
    let lens = rig.load(
        &body("(if (i32.eq (local.get $disc) (i32.const 0)) (then unreachable))"),
        GrantedCaps::default(),
        LensLimits::from_settings(&settings),
    );
    let fail = || rig.runtime.run(&lens, LensEvent::MeetingEnded(1)).outcome;
    for _ in 0..4 {
        assert_eq!(fail(), LensRunOutcome::Trap);
    }
    assert_ok(&rig.runtime.run(&lens, manual()));
    for _ in 0..4 {
        assert_eq!(fail(), LensRunOutcome::Trap);
    }
    // The tenth run is over the hourly limit: refused, which is not a failure.
    let refused = rig.runtime.run(&lens, LensEvent::MeetingEnded(1));
    assert_eq!(refused.error_code, Some("rate_limited"));
    assert!(!lens.is_quarantined());
}

#[test]
fn a_lens_runs_one_invocation_at_a_time() {
    let rig = rig();
    let limits =
        LensLimits::default().with_fuel(u64::MAX / 2).with_wall_timeout(Duration::from_millis(600));
    let lens = rig.load(&body("(loop $l (br $l))"), GrantedCaps::default(), limits);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| rig.runtime.run(&lens, manual()));
        std::thread::sleep(Duration::from_millis(150));
        let second = rig.runtime.run(&lens, manual());
        assert_eq!((second.outcome, second.error_code), (LensRunOutcome::Refused, Some("busy")));
        assert!(second.recorded);
        assert_eq!(first.join().expect("join").outcome, LensRunOutcome::Timeout);
    });
    // Free again afterwards.
    let third = rig.runtime.run(&lens, manual());
    assert_eq!(third.outcome, LensRunOutcome::Timeout);
}

#[test]
fn max_runs_per_hour_is_enforced() {
    let settings = LensSettings { max_runs_per_hour: 2, ..LensSettings::default() };
    let rig = rig_with(Services::default(), &settings, 2);
    let lens =
        rig.load(&body("(nop)"), GrantedCaps::default(), LensLimits::from_settings(&settings));
    assert_ok(&rig.runtime.run(&lens, manual()));
    assert_ok(&rig.runtime.run(&lens, manual()));
    let third = rig.runtime.run(&lens, manual());
    assert_eq!((third.outcome, third.error_code), (LensRunOutcome::Refused, Some("rate_limited")));
    assert!(!third.outcome.is_failure());
}

#[test]
fn disabled_lenses_never_run_and_leave_no_rows() {
    let settings = LensSettings { enabled: false, ..LensSettings::default() };
    let rig = rig_with(Services::default(), &settings, 2);
    let report = rig.run(&body("unreachable"), GrantedCaps::default(), manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Refused, Some("disabled")));
    assert_eq!(rig.recorder.rows().len(), 0);
}

#[test]
fn a_lens_waits_for_a_governor_permit_and_is_refused_without_one() {
    let engine = LensEngine::new().expect("engine");
    let governor = governor(1);
    let recorder = Arc::new(Recorder::default());
    let runtime = LensRuntime::new(
        engine.clone(),
        Arc::clone(&governor),
        Arc::clone(&recorder) as Arc<dyn RunRecorder>,
        Arc::new(NoServices),
        Arc::new(TestClock::new(NOW_MS)),
        &LensSettings::default(),
    )
    .with_permit_wait(Duration::from_millis(50));
    let component = engine.compile(&body("(nop)")).expect("compiles");
    let lens = engine
        .load(LensId::from_raw(1), &component, GrantedCaps::default(), LensLimits::default(), false)
        .expect("loads");
    let embed = governor.try_acquire(WorkClass::Embed, Cost::ONE).expect("the only core");
    let refused = runtime.run(&lens, manual());
    assert_eq!((refused.outcome, refused.error_code), (LensRunOutcome::Refused, Some("governor")));
    drop(embed);
    assert_ok(&runtime.run(&lens, manual()));
}

#[test]
fn higher_priority_work_revokes_a_running_lens_without_counting_a_failure() {
    let rig = rig_with(Services::default(), &LensSettings::default(), 1);
    let limits = LensLimits::default().with_fuel(u64::MAX / 2);
    let lens = rig.load(&body("(loop $l (br $l))"), GrantedCaps::default(), limits);
    std::thread::scope(|scope| {
        let run = scope.spawn(|| rig.runtime.run(&lens, manual()));
        std::thread::sleep(Duration::from_millis(150));
        let stt = rig
            .governor
            .acquire_until(
                WorkClass::Stt,
                Cost::ONE,
                std::time::Instant::now() + Duration::from_secs(5),
            )
            .expect("STT gets the core");
        let report = run.join().expect("join");
        assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Refused, Some("revoked")));
        assert!(report.duration < Duration::from_secs(2), "{:?}", report.duration);
        drop(stt);
    });
    assert!(!lens.is_quarantined());
}

// ------------------------------------------------- no ambient authority

#[test]
fn a_component_that_imports_anything_unlinked_never_runs() {
    let rig = rig();
    let imports = [
        r#"(import "wasi:filesystem/types@0.2.0" (instance))"#,
        r#"(import "wasi:filesystem/preopens@0.2.6" (instance (export "get-directories" (func (result (list (tuple u32 string)))))))"#,
        r#"(import "wasi:filesystem/types@0.2.6" (instance (export "read" (func (param "fd" u32) (param "len" u64) (result (list u8))))))"#,
        r#"(import "wasi:sockets/tcp-create-socket@0.2.6" (instance (export "create-tcp-socket" (func (param "family" u8) (result u32)))))"#,
        r#"(import "wasi:sockets/udp@0.2.6" (instance (export "send" (func (param "data" (list u8))))))"#,
        r#"(import "wasi:filesystem/preopens@0.2.0" (instance))"#,
        r#"(import "wasi:sockets/tcp@0.2.0" (instance))"#,
        r#"(import "wasi:sockets/ip-name-lookup@0.2.0" (instance))"#,
        r#"(import "wasi:cli/environment@0.2.0" (instance (export "get-environment" (func (result (list (tuple string string)))))))"#,
        r#"(import "wasi:cli/environment@0.2.0" (instance (export "get-arguments" (func (result (list string))))))"#,
        r#"(import "wasi:cli/stdout@0.2.0" (instance))"#,
        r#"(import "wasi:cli/exit@0.2.0" (instance (export "exit" (func (param "status" (result))))))"#,
        r#"(import "wasi:clocks/wall-clock@0.2.0" (instance))"#,
        r#"(import "wasi:clocks/monotonic-clock@0.2.0" (instance (export "now" (func (result u64)))))"#,
        r#"(import "wasi:http/outgoing-handler@0.2.0" (instance))"#,
        r#"(import "aftersight:lens/act@0.1.0" (instance))"#,
        // Another version of an allowed interface.
        r#"(import "aftersight:lens/clock@0.2.0" (instance))"#,
        r#"(import "wasi:random/random@0.3.0" (instance))"#,
        r#"(import "wasi:random/insecure@0.2.0" (instance))"#,
        r#"(import "spawn" (func))"#,
        // A known interface with the wrong signature.
        r#"(import "aftersight:lens/clock@0.1.0" (instance (export "now-coarse" (func (result u32)))))"#,
        // A function the interface does not have.
        r#"(import "aftersight:lens/clock@0.1.0" (instance (export "now-precise" (func (result u64)))))"#,
    ];
    for import in imports {
        let wasm = bytes(&Wat { imports: import, body: "(nop)", ..Wat::default() });
        let component = rig.engine.compile(&wasm).expect("valid component");
        let loaded = rig.engine.load(
            LensId::from_raw(1),
            &component,
            GrantedCaps::default(),
            LensLimits::default(),
            false,
        );
        assert_eq!(loaded.err(), Some(LensError::UnknownImport), "{import}");
    }
}

#[test]
fn a_component_without_the_worlds_handle_is_invalid() {
    let rig = rig();
    let no_handle = wat::parse_str("(component)").expect("parses");
    let component = rig.engine.compile(&no_handle).expect("valid component");
    let loaded = rig.engine.load(
        LensId::from_raw(1),
        &component,
        GrantedCaps::default(),
        LensLimits::default(),
        false,
    );
    assert_eq!(loaded.err(), Some(LensError::Invalid));
    assert_eq!(rig.engine.compile(b"not wasm").err(), Some(LensError::Invalid));
    let huge = vec![0u8; crate::MAX_COMPONENT_BYTES + 1];
    assert_eq!(rig.engine.compile(&huge).err(), Some(LensError::TooLarge));
}

#[test]
fn wasi_random_is_linked_for_any_0_2_release_and_capped() {
    let rig = rig();
    let ok = bytes(&Wat {
        imports: RANDOM_IMPORT,
        core_imports: r#"(import "host" "rand64" (func $rand64 (result i64)))
                         (import "host" "randbytes" (func $randbytes (param i64 i32)))"#,
        host: r#"(export "rand64" (func $rand64)) (export "randbytes" (func $randbytes))"#,
        body: "(local.set $x (call $rand64))
               (call $randbytes (i64.const 32) (i32.const 2048))
               (if (i32.ne (i32.load (i32.const 2052)) (i32.const 32)) (then unreachable))",
        ..Wat::default()
    });
    assert_ok(&rig.run(&ok, GrantedCaps::default(), manual()));
    let greedy = bytes(&Wat {
        imports: RANDOM_IMPORT,
        core_imports: r#"(import "host" "rand64" (func $rand64 (result i64)))
                         (import "host" "randbytes" (func $randbytes (param i64 i32)))"#,
        host: r#"(export "rand64" (func $rand64)) (export "randbytes" (func $randbytes))"#,
        body: "(call $randbytes (i64.const 1048576) (i32.const 2048))",
        ..Wat::default()
    });
    let report = rig.run(&greedy, GrantedCaps::default(), manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Trap, Some("random_len")));
}

#[test]
fn the_clock_has_one_second_resolution() {
    let rig = rig();
    let wasm = bytes(&Wat {
        imports: CLOCK_IMPORT,
        core_imports: r#"(import "host" "now" (func $now (result i64)))"#,
        host: r#"(export "now" (func $now))"#,
        body: "(if (i64.ne (call $now) (i64.const 1700000123)) (then unreachable))",
        ..Wat::default()
    });
    assert_ok(&rig.run(&wasm, GrantedCaps::default(), manual()));
}

#[test]
fn host_calls_are_budgeted_per_run() {
    let rig = rig();
    let wasm = bytes(&Wat {
        imports: CLOCK_IMPORT,
        core_imports: r#"(import "host" "now" (func $now (result i64)))"#,
        host: r#"(export "now" (func $now))"#,
        body: "(loop $l
                 (drop (call $now))
                 (local.set $n (i32.add (local.get $n) (i32.const 1)))
                 (br_if $l (i32.lt_u (local.get $n) (i32.const 20000))))",
        ..Wat::default()
    });
    let report = rig.run(&wasm, GrantedCaps::default(), manual());
    assert_eq!((report.outcome, report.error_code), (LensRunOutcome::Trap, Some("host_calls")));
}

#[test]
fn logging_never_traps_and_is_capped() {
    let rig = rig();
    let wasm = bytes(&Wat {
        imports: LOG_IMPORT,
        core_imports: r#"(import "host" "log" (func $log (param i32 i32 i32)))"#,
        host: r#"(export "log" (func $log))"#,
        body: "(call $log (i32.const 0) (i32.const 200) (i32.const 11))
               (call $log (i32.const 3) (i32.const 0) (i32.const 100000))",
        ..Wat::default()
    });
    assert_ok(&rig.run(&wasm, GrantedCaps::default(), manual()));
    assert_eq!(crate::host::cut("ééé", 3), "é");
}

// ------------------------------------------------------ output size caps

/// `storage.put("k", <len bytes at 0>, <sources at 3000, count>)`, then
/// checks the result's discriminant and error code.
pub(super) fn put(len: u32, sources: u32, expect: Option<u32>) -> Vec<u8> {
    let check = match expect {
        None => expect_byte(2048, 0),
        Some(code) => format!("{}{}", expect_byte(2048, 1), expect_byte(2049, code)),
    };
    let imports = storage_import();
    bytes(&Wat {
        imports: &imports,
        core_imports: r#"(import "host" "put" (func $put (param i32 i32 i32 i32 i32 i32 i32)))"#,
        host: r#"(export "put" (func $put))"#,
        // Source 0: episode 7 (discriminant 3, id at +8).
        data: r#"(data (i32.const 3000) "\03") (data (i32.const 3008) "\07")"#,
        body: &format!(
            "(call $put (i32.const 100) (i32.const 1) (i32.const 0) (i32.const {len})
                        (i32.const 3000) (i32.const {sources}) (i32.const 2048))
             {check}"
        ),
    })
}

#[test]
fn storage_needs_its_capability_and_enforces_value_and_quota_caps() {
    let rig = rig();
    let storage = || caps(&["storage"]);
    let episode = LensEvent::EpisodeEnded(7);
    // 0 not-granted, 1 invalid-input, 2 too-large, 3 quota-exceeded.
    assert_ok(&rig.run(&put(10, 0, Some(0)), GrantedCaps::default(), episode.clone()));
    assert_ok(&rig.run(&put(65_537, 0, Some(2)), storage(), episode.clone()));
    assert_ok(&rig.run(&put(65_536, 1, None), storage(), episode.clone()));
    // Episode 7 was never handed to this run.
    assert_ok(&rig.run(&put(10, 1, Some(1)), storage(), LensEvent::EpisodeEnded(8)));
    let puts = rig.services.puts.lock().expect("puts").clone();
    // The service sees the value sealed with the lens key, never plaintext.
    assert_eq!(puts, [("k".to_owned(), 65_536 + aftersight_crypto::LENS_VALUE_OVERHEAD, 1)]);

    // The quota counts the key and the sealed value (5 + 44 bytes here).
    let full = Services { usage: STORAGE_QUOTA - 100, ..Services::default() };
    let rig = rig_with(full, &LensSettings::default(), 2);
    assert_ok(&rig.run(&put(100, 0, Some(3)), storage(), episode.clone()));
    assert_ok(&rig.run(&put(5, 0, None), storage(), episode));
}

/// `suggest.emit({title "k", body <len bytes at 0>, sources})`.
fn emit(body_len: u32, sources: u32, expect: Option<u32>) -> Vec<u8> {
    let check = match expect {
        // ok, id 42
        None => format!(
            "{}(if (i64.ne (i64.load (i32.const 2056)) (i64.const 42)) (then unreachable))",
            expect_byte(2048, 0)
        ),
        Some(code) => format!("{}{}", expect_byte(2048, 1), expect_byte(2056, code)),
    };
    let imports = suggest_import();
    bytes(&Wat {
        imports: &imports,
        core_imports: r#"(import "host" "emit" (func $emit (param i32 i32 i32 i32 i32 i32 i32)))"#,
        host: r#"(export "emit" (func $emit))"#,
        data: r#"(data (i32.const 3000) "\03") (data (i32.const 3008) "\07")
                 (data (i32.const 4000) "plain text body")"#,
        body: &format!(
            "(call $emit (i32.const 100) (i32.const 1) (i32.const 4000) (i32.const {body_len})
                         (i32.const 3000) (i32.const {sources}) (i32.const 2048))
             {check}"
        ),
    })
}

#[test]
fn suggestions_need_their_capability_a_received_source_and_a_4_kb_body() {
    let rig = rig();
    let suggest = || caps(&["suggest"]);
    let episode = LensEvent::EpisodeEnded(7);
    assert_ok(&rig.run(&emit(15, 1, Some(0)), GrantedCaps::default(), episode.clone()));
    assert_ok(&rig.run(&emit(4_097, 1, Some(2)), suggest(), episode.clone()));
    assert_ok(&rig.run(&emit(15, 0, Some(1)), suggest(), episode.clone()));
    assert_ok(&rig.run(&emit(15, 1, Some(1)), suggest(), LensEvent::EpisodeEnded(9)));
    assert_ok(&rig.run(&emit(4_096, 1, None), suggest(), episode));
    let emitted = rig.services.emitted.lock().expect("emitted").clone();
    assert_eq!(emitted.len(), 1);
    // The 4,096 bytes are the text and NULs: control characters are dropped
    // and the host's label is appended.
    assert_eq!(emitted[0].body, "plain text body\n\nfrom Test Lens");
    assert!(matches!(emitted[0].sources.as_slice(), [SourceRef::Episode(7)]));
}

/// `egress.request(<host at 5000, len>, <method>, "/", [], <body>)`.
/// Method 0 is `get`, 1 is `post`; `with_body` sends `{"q":1}`.
fn request(host_len: u32, method: u32, with_body: bool, expect: Option<u32>) -> Vec<u8> {
    let check = match expect {
        None => format!(
            "{}(if (i32.ne (i32.load16_u (i32.const 2052)) (i32.const 200)) (then unreachable))",
            expect_byte(2048, 0)
        ),
        Some(code) => format!("{}{}", expect_byte(2048, 1), expect_byte(2052, code)),
    };
    let body = if with_body {
        "(i32.const 1) (i32.const 5200) (i32.const 7)"
    } else {
        "(i32.const 0) (i32.const 0) (i32.const 0)"
    };
    let imports = egress_import();
    bytes(&Wat {
        imports: &imports,
        core_imports: r#"(import "host" "request"
            (func $request (param i32 i32 i32 i32 i32 i32 i32 i32 i32 i32 i32)))"#,
        host: r#"(export "request" (func $request))"#,
        data: r#"(data (i32.const 5000) "api.example.comx") (data (i32.const 5100) "/")
                 (data (i32.const 5200) "{\"q\":1}")"#,
        body: &format!(
            "(call $request (i32.const 5000) (i32.const {host_len}) (i32.const {method})
                            (i32.const 5100) (i32.const 1) (i32.const 0) (i32.const 0)
                            {body} (i32.const 2048))
             {check}"
        ),
    })
}

#[test]
fn egress_goes_only_to_the_exact_granted_host() {
    let rig = rig();
    // Egress also needs something to have read.
    let granted = || caps(&["read:screen", "egress:api.example.com"]);
    assert_ok(&rig.run(&request(15, 1, true, Some(0)), GrantedCaps::default(), manual()));
    // "api.example.comx" is another host.
    assert_ok(&rig.run(&request(16, 1, true, Some(0)), granted(), manual()));
    // Phase 2: POST with a text body only (1 = invalid-input).
    assert_ok(&rig.run(&request(15, 0, false, Some(1)), granted(), manual()));
    assert_ok(&rig.run(&request(15, 1, false, Some(1)), granted(), manual()));
    assert_ok(&rig.run(&request(15, 1, true, None), granted(), manual()));
    assert_eq!(*rig.services.egress.lock().expect("egress"), ["api.example.com"]);
}

// ------------------------------------------------------------ capabilities

#[test]
fn act_capabilities_parse_and_are_always_refused() {
    for name in ["act:send-email", "act-click", "act:type"] {
        let cap = Capability::parse(name).expect("reserved names parse");
        assert!(matches!(cap, Capability::Reserved(_)));
        assert_eq!(cap.to_string(), name);
        assert_eq!(cap.grantable(true), Err(CapabilityError::Reserved));
        assert_eq!(GrantedCaps::new([cap], true).err(), Some(CapabilityError::Reserved));
    }
    assert_eq!(Capability::parse("act:"), Err(CapabilityError::Unknown));
}

#[test]
fn unsigned_lenses_never_get_egress_audio_or_people() {
    for name in ["egress:api.example.com", "read:audio", "read:people"] {
        let cap = Capability::parse(name).expect("parses");
        assert_eq!(cap.grantable(false), Err(CapabilityError::UnsignedRefused), "{name}");
        assert_eq!(cap.grantable(true), Ok(()), "{name}");
    }
    for name in ["read:screen", "read:memory", "storage", "suggest", "schedule:daily", "llm:local"]
    {
        assert_eq!(Capability::parse(name).expect("parses").grantable(false), Ok(()), "{name}");
    }
}

#[test]
fn egress_hosts_are_one_exact_name() {
    let bad = [
        "egress:*.example.com",
        "egress:example",
        "egress:Example.com",
        "egress:example.com:443",
        "egress:example.com/path",
        "egress:10.0.0.1",
        "egress:example.com.",
        "egress:-bad.example.com",
        "egress:",
    ];
    for name in bad {
        assert_eq!(Capability::parse(name), Err(CapabilityError::BadHost), "{name}");
    }
    assert_eq!(
        Capability::parse("egress:api.example.com"),
        Ok(Capability::Egress("api.example.com".to_owned()))
    );
    assert_eq!(Capability::parse("read:everything"), Err(CapabilityError::Unknown));
}

// --------------------------------------------------- the encrypted cache

fn lens_key(lens: LensId) -> LensKey {
    let master = MasterKey::generate().expect("rng");
    let root = derive_key(&master, KeyClass::LensRoot, b"").expect("root");
    wrap_lens_key(&root, lens).expect("wrap").0
}

#[test]
fn the_cache_hits_after_a_miss_and_the_entry_is_encrypted() {
    let rig = rig();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = ComponentCache::new(dir.path()).expect("cache");
    let lens = LensId::from_raw(1);
    let key = lens_key(lens);
    let wasm = body("(nop)");
    let (_, first) = cache.load_or_compile(&rig.engine, lens, &key, &wasm).expect("first");
    assert_eq!(first, CacheOutcome::Miss);
    let (component, second) = cache.load_or_compile(&rig.engine, lens, &key, &wasm).expect("again");
    assert_eq!(second, CacheOutcome::Hit);
    let loaded = rig
        .engine
        .load(lens, &component, GrantedCaps::default(), LensLimits::default(), false)
        .expect("loads");
    assert_ok(&rig.runtime.run(&loaded, manual()));

    let path = cache.entry_path(&rig.engine, lens, &crate::wasm_sha256(&wasm));
    let stored = std::fs::read(&path).expect("entry");
    assert_eq!(&stored[..4], b"ASM1");
    for plaintext in [b"ALC1".as_slice(), b"\x7fELF", b"\xcf\xfa\xed\xfe", b"wasmtime"] {
        assert!(!stored.windows(plaintext.len()).any(|w| w == plaintext), "{plaintext:?} leaked");
    }
}

#[test]
fn a_tampered_foreign_or_mismatched_entry_is_never_loaded() {
    let rig = rig();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = ComponentCache::new(dir.path()).expect("cache");
    let one = LensId::from_raw(1);
    let two = LensId::from_raw(2);
    let key_one = lens_key(one);
    let key_two = lens_key(two);
    let wasm_a = body("(nop)");
    let wasm_b = body("(drop (i32.const 2))");
    let sha_a = crate::wasm_sha256(&wasm_a);
    let sha_b = crate::wasm_sha256(&wasm_b);
    let _ = cache.load_or_compile(&rig.engine, one, &key_one, &wasm_a).expect("a");
    let entry_a = cache.entry_path(&rig.engine, one, &sha_a);

    // One flipped byte fails ASM1 authentication.
    let mut tampered = std::fs::read(&entry_a).expect("read");
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    std::fs::write(&entry_a, &tampered).expect("write");
    let (_, outcome) = cache.load_or_compile(&rig.engine, one, &key_one, &wasm_a).expect("a");
    assert_eq!(outcome, CacheOutcome::Rejected);
    assert_eq!(
        cache.load_or_compile(&rig.engine, one, &key_one, &wasm_a).expect("a").1,
        CacheOutcome::Hit,
        "rewritten after the rejection"
    );

    // Lens 1's entry copied into lens 2's place: another key and lens id.
    let entry_two = cache.entry_path(&rig.engine, two, &sha_a);
    std::fs::copy(&entry_a, &entry_two).expect("copy");
    let (_, outcome) = cache.load_or_compile(&rig.engine, two, &key_two, &wasm_a).expect("two");
    assert_eq!(outcome, CacheOutcome::Rejected);

    // Same lens and key, but the entry was compiled from other wasm: it
    // authenticates, and its source hash differs, so it is not loaded.
    let entry_b = cache.entry_path(&rig.engine, one, &sha_b);
    std::fs::copy(&entry_a, &entry_b).expect("copy");
    let (component, outcome) =
        cache.load_or_compile(&rig.engine, one, &key_one, &wasm_b).expect("b");
    assert_eq!(outcome, CacheOutcome::Rejected);
    // What was returned is wasm B, compiled fresh: it runs B's body.
    let loaded = rig
        .engine
        .load(one, &component, GrantedCaps::default(), LensLimits::default(), false)
        .expect("loads");
    assert_ok(&rig.runtime.run(&loaded, manual()));
    assert_eq!(
        cache.load_or_compile(&rig.engine, one, &key_one, &wasm_b).expect("b").1,
        CacheOutcome::Hit
    );
}

#[test]
fn cache_keys_cover_the_engine_and_the_lens() {
    let rig = rig();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = ComponentCache::new(dir.path()).expect("cache");
    let sha = [7u8; 32];
    let one = cache.entry_path(&rig.engine, LensId::from_raw(1), &sha);
    assert_ne!(one, cache.entry_path(&rig.engine, LensId::from_raw(2), &sha));
    assert_ne!(one, cache.entry_path(&rig.engine, LensId::from_raw(1), &[8u8; 32]));
    // Same configuration, same key: a second engine finds the same entry.
    let other = LensEngine::new().expect("engine");
    assert_eq!(rig.engine.compatibility_key(), other.compatibility_key());
    assert_eq!(crate::WASMTIME_VERSION, "52.0.1");
}

// ------------------------------------------- TP2-15: fixture components

/// `fixtures/hello_lens.rs`, compiled with `rustc` for `wasm32-unknown-unknown`
/// and made a component against `lenses/wit` with `wit-component`, once per
/// test binary.
pub(super) fn rust_guest() -> &'static [u8] {
    static GUEST: OnceLock<Vec<u8>> = OnceLock::new();
    GUEST.get_or_init(|| build_guest("hello_lens"))
}

/// `fixtures/probe_lens.rs`, the scriptable lens of TP2-17.
pub(super) fn probe_guest() -> &'static [u8] {
    static GUEST: OnceLock<Vec<u8>> = OnceLock::new();
    GUEST.get_or_init(|| build_guest("probe_lens"))
}

fn build_guest(name: &str) -> Vec<u8> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join(name).with_extension("wasm");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let built = Command::new(rustc)
        .current_dir(manifest)
        .args(["--edition", "2021", "--crate-type", "cdylib", "--crate-name", name])
        .args(["--target", "wasm32-unknown-unknown"])
        .args(["-C", "opt-level=s", "-C", "panic=abort", "-C", "strip=debuginfo", "-o"])
        .arg(&out)
        .arg(manifest.join("fixtures").join(name).with_extension("rs"))
        .output()
        .expect("run rustc");
    assert!(
        built.status.success(),
        "building the Rust guest failed; rust-toolchain.toml lists the \
             wasm32-unknown-unknown target (rustup target add wasm32-unknown-unknown):\n{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let mut module = std::fs::read(&out).expect("guest module");
    let mut resolve = wit_parser::Resolve::default();
    let (package, _) = resolve.push_dir(manifest.join("../../lenses/wit")).expect("wit");
    let world = resolve.select_world(&[package], Some("lens")).expect("world");
    wit_component::embed_component_metadata(
        &mut module,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
        false,
    )
    .expect("embed");
    wit_component::ComponentEncoder::default()
        .module(&module)
        .expect("module")
        .validate(true)
        .encode()
        .expect("component")
}

pub(super) fn command(name: &str) -> LensEvent {
    LensEvent::Manual(crate::wit::ManualInvocation { command: name.to_owned(), args: Vec::new() })
}

#[test]
fn the_rust_hello_lens_reads_a_frame_and_emits_a_suggestion() {
    let rig = rig();
    let both = || caps(&["read:screen", "suggest"]);
    let report = rig.run(rust_guest(), both(), command("hello"));
    assert_ok(&report);
    let emitted = rig.services.emitted.lock().expect("emitted").clone();
    assert_eq!(emitted.len(), 1);
    let labelled = format!("{FRAME_FIVE}\n\nfrom Test Lens");
    assert_eq!((emitted[0].title.as_str(), emitted[0].body.as_str()), ("hello", labelled.as_str()));
    assert!(matches!(emitted[0].sources.as_slice(), [SourceRef::Frame(5)]));
    let rows = rig.recorder.rows();
    assert_eq!((rows[0].trigger.as_str(), rows[0].outcome), ("manual", LensRunOutcome::Ok));

    // Without `suggest` the emit is refused with a typed error, so the lens
    // returns its own `err`: counted as `lens_error`, nothing emitted.
    let refused = rig.run(rust_guest(), caps(&["read:screen"]), command("hello"));
    assert_eq!((refused.outcome, refused.error_code), (LensRunOutcome::Ok, Some("lens_error")));
    let other = rig.run(rust_guest(), both(), LensEvent::MeetingEnded(1));
    assert_eq!(other.error_code, Some("lens_error"));
    assert_eq!(rig.services.emitted.lock().expect("emitted").len(), 1);
}

fn query_frame_import() -> String {
    format!(
        r#"(import "aftersight:lens/query@0.1.0" (instance $query
    {ERROR}
    (export "get-frame-text" (func (param "id" s64) (result (result (option string) (error $err)))))))
  (alias export $query "get-frame-text" (func $query.frame))
  (core func $frame (canon lower (func $query.frame) {LOWER}))"#
    )
}

#[test]
fn the_wat_hello_lens_handles_manual_hello_and_emits_a_suggestion() {
    let rig = rig();
    let imports = format!("{}\n{}", query_frame_import(), suggest_import());
    let wasm = bytes(&Wat {
        imports: &imports,
        core_imports: r#"(import "host" "frame" (func $frame (param i64 i32)))
                         (import "host" "emit" (func $emit (param i32 i32 i32 i32 i32 i32 i32)))"#,
        host: r#"(export "frame" (func $frame)) (export "emit" (func $emit))"#,
        data: r#"(data (i32.const 3000) "\00") (data (i32.const 3008) "\05")
                 (data (i32.const 4100) "hello")"#,
        body: &format!(
            "(if (i32.ne (local.get $disc) (i32.const 3)) (then unreachable))
             (if (i32.ne (local.get $p2) (i32.const 5)) (then unreachable))
             (if (i32.ne (i32.load (i32.wrap_i64 (local.get $p1))) (i32.load (i32.const 4100)))
               (then unreachable))
             (call $frame (i64.const 5) (i32.const 2048))
             {}{}
             (call $emit (i32.const 4100) (i32.const 5)
                         (i32.load (i32.const 2056)) (i32.load (i32.const 2060))
                         (i32.const 3000) (i32.const 1) (i32.const 2064))
             {}",
            expect_byte(2048, 0),
            expect_byte(2052, 1),
            expect_byte(2064, 0)
        ),
    });
    let both = caps(&["read:screen", "suggest"]);
    assert_ok(&rig.run(&wasm, both, command("hello")));
    let emitted = rig.services.emitted.lock().expect("emitted").clone();
    assert_eq!(emitted.len(), 1);
    let labelled = format!("{FRAME_FIVE}\n\nfrom Test Lens");
    assert_eq!((emitted[0].title.as_str(), emitted[0].body.as_str()), ("hello", labelled.as_str()));
    assert!(matches!(emitted[0].sources.as_slice(), [SourceRef::Frame(5)]));
    let other = rig.run(&wasm, caps(&["read:screen", "suggest"]), command("help"));
    assert_eq!((other.outcome, other.error_code), (LensRunOutcome::Trap, Some("unreachable")));
}

#[test]
fn rust_guest_limits_loop_memory_and_emits() {
    let rig = rig();
    let none = GrantedCaps::default;

    // Infinite loop: fuel stops it well inside the 5 s wall limit.
    let fuel = rig.run(rust_guest(), none(), command("spin"));
    assert_eq!(fuel.outcome, LensRunOutcome::Fuel);
    assert!(fuel.duration < Duration::from_secs(5), "{:?}", fuel.duration);
    // With fuel that would last minutes, the epoch deadline stops it.
    let limits =
        LensLimits::default().with_fuel(u64::MAX / 2).with_wall_timeout(Duration::from_millis(250));
    let lens = rig.load(rust_guest(), none(), limits);
    let started = Instant::now();
    let timeout = rig.runtime.run(&lens, command("spin"));
    assert_eq!(timeout.outcome, LensRunOutcome::Timeout);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());

    // 200 MB allocation: the limiter traps it.
    let alloc = rig.run(rust_guest(), none(), command("alloc"));
    assert_eq!((alloc.outcome, alloc.error_code), (LensRunOutcome::Memory, Some("memory_limit")));

    // Up to 10,000 emits: the host accepts SUGGESTIONS_PER_RUN_MAX, then
    // answers `rate-limited` and the guest stops.
    let many = rig.run(rust_guest(), caps(&["read:screen", "suggest"]), command("emit-many"));
    assert_ok(&many);
    let emitted = rig.services.emitted.lock().expect("emitted").len();
    assert_eq!(emitted, usize::try_from(SUGGESTIONS_PER_RUN_MAX).expect("small"));

    // Two clock reads in one run agree.
    assert_ok(&rig.run(rust_guest(), none(), command("clock")));
}

#[test]
fn ten_thousand_suggestion_emits_are_capped_per_run() {
    let rig = rig();
    let imports = suggest_import();
    // Episode 7 arrives with the event, so each emit cites a received source.
    // Counts `rate-limited` (4) answers in $x; any other error traps.
    let wasm = bytes(&Wat {
        imports: &imports,
        core_imports: r#"(import "host" "emit" (func $emit (param i32 i32 i32 i32 i32 i32 i32)))"#,
        host: r#"(export "emit" (func $emit))"#,
        data: r#"(data (i32.const 3000) "\03") (data (i32.const 3008) "\07")"#,
        body: "(loop $l
                 (call $emit (i32.const 100) (i32.const 1) (i32.const 200) (i32.const 11)
                             (i32.const 3000) (i32.const 1) (i32.const 2048))
                 (if (i32.eq (i32.load8_u (i32.const 2048)) (i32.const 1))
                   (then
                     (if (i32.ne (i32.load8_u (i32.const 2056)) (i32.const 4)) (then unreachable))
                     (local.set $x (i64.add (local.get $x) (i64.const 1)))))
                 (local.set $n (i32.add (local.get $n) (i32.const 1)))
                 (br_if $l (i32.lt_u (local.get $n) (i32.const 10000))))
               (if (i64.ne (local.get $x) (i64.const 9984)) (then unreachable))",
    });
    assert_eq!(SUGGESTIONS_PER_RUN_MAX, 16, "the body expects 10,000 - 16 refusals");
    assert_ok(&rig.run(&wasm, caps(&["suggest"]), LensEvent::EpisodeEnded(7)));
    assert_eq!(rig.services.emitted.lock().expect("emitted").len(), 16);
    // The cap is per run: the next run gets its own 16.
    assert_ok(&rig.run(&wasm, caps(&["suggest"]), LensEvent::EpisodeEnded(7)));
    assert_eq!(rig.services.emitted.lock().expect("emitted").len(), 32);
}

#[test]
fn now_coarse_never_leaks_sub_second_time() {
    let second = 1_700_000_123_i64;
    let clock_lens = |expected: i64| {
        bytes(&Wat {
            imports: CLOCK_IMPORT,
            core_imports: r#"(import "host" "now" (func $now (result i64)))"#,
            host: r#"(export "now" (func $now))"#,
            body: &format!("(if (i64.ne (call $now) (i64.const {expected})) (then unreachable))"),
            ..Wat::default()
        })
    };
    // Every millisecond inside one second reads the same value.
    for ms in [0, 1, 499, 500, 999] {
        let rig = rig_at(Services::default(), &LensSettings::default(), 2, second * 1_000 + ms);
        assert_ok(&rig.run(&clock_lens(second), GrantedCaps::default(), manual()));
    }
    let next = rig_at(Services::default(), &LensSettings::default(), 2, (second + 1) * 1_000);
    assert_ok(&next.run(&clock_lens(second + 1), GrantedCaps::default(), manual()));
    // No WASI clock is linked at all (fine time would come from there).
    for import in [
        r#"(import "wasi:clocks/monotonic-clock@0.2.6" (instance (export "now" (func (result u64)))))"#,
        r#"(import "wasi:clocks/wall-clock@0.2.6" (instance (export "resolution" (func (result u64)))))"#,
    ] {
        let wasm = bytes(&Wat { imports: import, body: "(nop)", ..Wat::default() });
        let component = next.engine.compile(&wasm).expect("valid component");
        let loaded = next.engine.load(
            LensId::from_raw(1),
            &component,
            GrantedCaps::default(),
            LensLimits::default(),
            false,
        );
        assert_eq!(loaded.err(), Some(LensError::UnknownImport), "{import}");
    }
}

#[test]
fn any_flipped_byte_of_a_cached_component_is_rejected_and_recompiled() {
    let rig = rig();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = ComponentCache::new(dir.path()).expect("cache");
    let lens = LensId::from_raw(1);
    let key = lens_key(lens);
    let wasm = rust_guest();
    let _ = cache.load_or_compile(&rig.engine, lens, &key, wasm).expect("compile");
    let entry = cache.entry_path(&rig.engine, lens, &crate::wasm_sha256(wasm));
    let clean = std::fs::read(&entry).expect("entry");
    // The header, the first chunk, the middle of the compiled code, the tag.
    for at in [5, 60, clean.len() / 2, clean.len() - 1] {
        let mut tampered = clean.clone();
        tampered[at] ^= 0x40;
        std::fs::write(&entry, &tampered).expect("write");
        let (component, outcome) = cache.load_or_compile(&rig.engine, lens, &key, wasm).expect("a");
        assert_eq!(outcome, CacheOutcome::Rejected, "byte {at}");
        // What came back was recompiled and works.
        let loaded = rig
            .engine
            .load(lens, &component, caps(&["read:screen", "suggest"]), LensLimits::default(), false)
            .expect("loads");
        assert_ok(&rig.runtime.run(&loaded, command("hello")));
        assert_eq!(
            cache.load_or_compile(&rig.engine, lens, &key, wasm).expect("b").1,
            CacheOutcome::Hit,
            "rewritten after byte {at}"
        );
    }
}

#[test]
fn cache_files_hold_no_plaintext_wasm_or_compiled_code() {
    let rig = rig();
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = ComponentCache::new(dir.path()).expect("cache");
    let lens = LensId::from_raw(1);
    let key = lens_key(lens);
    let wasm = rust_guest();
    let (component, _) = cache.load_or_compile(&rig.engine, lens, &key, wasm).expect("compile");
    let serialized = component.serialize().expect("serialize");
    // Markers from the wasm and from wasmtime's serialized artifact. Each is
    // first shown to be in the plaintext, so its absence below means something.
    let markers: [&[u8]; 6] = [
        b"\0asm",
        b"aftersight:lens",
        b"get-frame-text",
        b"cabi_realloc",
        b"emit-many",
        b"wasmtime",
    ];
    let in_plaintext: Vec<&[u8]> = markers
        .iter()
        .copied()
        .filter(|m| {
            serialized.windows(m.len()).any(|w| w == *m) || wasm.windows(m.len()).any(|w| w == *m)
        })
        .collect();
    assert!(in_plaintext.len() >= 4, "markers present in plaintext: {}", in_plaintext.len());
    let mut files = 0;
    for entry in std::fs::read_dir(dir.path()).expect("cache dir") {
        let stored = std::fs::read(entry.expect("entry").path()).expect("read");
        files += 1;
        assert_eq!(&stored[..4], b"ASM1");
        assert_eq!(stored[5], 2, "content type lens-component");
        for marker in &in_plaintext {
            assert!(
                !stored.windows(marker.len()).any(|w| w == *marker),
                "{marker:?} in cache file"
            );
        }
        // Not a copy of the plaintext with a header: ciphertext looks random.
        let zeros = stored.len() - stored.iter().filter(|b| **b != 0).count();
        assert!(zeros * 50 < stored.len(), "{zeros} zero bytes of {}", stored.len());
    }
    assert_eq!(files, 1);
}

pub(super) fn open_capture_db(dir: &Path) -> CaptureDb {
    open_capture_db_with(dir, &MasterKey::generate().expect("rng"))
}

pub(super) fn open_capture_db_with(dir: &Path, master: &MasterKey) -> CaptureDb {
    let key = |class| derive_key(master, class, b"").expect("key class");
    CaptureDb::open(
        dir,
        &key(KeyClass::Db),
        WriterSecrets {
            media_root: key(KeyClass::MediaRoot),
            audio_root: key(KeyClass::AudioRoot),
            audit_key: key(KeyClass::Audit),
        },
        Arc::new(NopMediaCleanup),
        "0.3.0-tp2-15",
        &aftersight_core::SystemClock,
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

#[test]
fn five_traps_quarantine_the_lens_in_the_database() {
    let tokio = tokio::runtime::Runtime::new().expect("tokio");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = {
        let _entered = tokio.enter();
        open_capture_db(dir.path())
    };
    let id = tokio
        .block_on(db.writer().register_lens(LensRegistration {
            package_id: "dev.aftersight.test.hello".to_owned(),
            version: "0.1.0".to_owned(),
            wasm_sha256: crate::wasm_sha256(rust_guest()),
            installed_at: NOW_MS,
        }))
        .expect("register");
    let engine = LensEngine::new().expect("engine");
    let runtime = LensRuntime::new(
        engine.clone(),
        governor(2),
        Arc::new(DbRunRecorder::new(db.writer().clone(), tokio.handle().clone())),
        Arc::new(Services::default()),
        Arc::new(TestClock::new(NOW_MS)),
        &LensSettings::default(),
    );
    let component = engine.compile(rust_guest()).expect("compiles");
    let lens = engine
        .load(
            LensId::from_raw(id),
            &component,
            GrantedCaps::default(),
            LensLimits::default(),
            false,
        )
        .expect("loads");

    assert_ok(&runtime.run(&lens, command("clock")));
    for n in 1..=LENS_QUARANTINE_AFTER {
        let report = runtime.run(&lens, command("trap"));
        assert_eq!(
            (report.outcome, report.error_code),
            (LensRunOutcome::Trap, Some("unreachable"))
        );
        assert!(report.recorded);
        assert_eq!(report.quarantined, n == LENS_QUARANTINE_AFTER, "run {n}");
    }
    assert!(lens.is_quarantined());
    // A quarantined lens does not run again, and leaves no row.
    let refused = runtime.run(&lens, command("clock"));
    assert!(!refused.recorded);

    let reader = db.reader();
    assert_eq!(
        tokio.block_on(reader.lens_state(id)).expect("state").as_deref(),
        Some("quarantined")
    );
    let rows = tokio.block_on(reader.lens_runs(id)).expect("rows");
    let outcomes: Vec<_> = rows.iter().map(|row| row.run.outcome).collect();
    assert_eq!(
        outcomes,
        [
            LensRunOutcome::Ok,
            LensRunOutcome::Trap,
            LensRunOutcome::Trap,
            LensRunOutcome::Trap,
            LensRunOutcome::Trap,
            LensRunOutcome::Trap
        ]
    );
    for row in &rows {
        assert_eq!(row.run.trigger, "manual");
        assert!(row.run.fuel_used > 0, "fuel recorded");
        assert!(row.run.mem_peak >= 65_536, "peak memory recorded");
    }
    assert_eq!(rows[1].run.error_code.as_deref(), Some("unreachable"));
}

// ------------------------------------------------------------ measurement

/// Measures against `PERF_BUDGET.md` (lens cold start under 150 ms with the
/// compiled-component cache warm on disk; warm invocation under 10 ms host
/// overhead) and the fuel rate recorded in ADR 0050. Timing depends on the
/// machine and its load, so it is not a CI check. Run with
/// `cargo test --release -p aftersight-lens measure -- --ignored --nocapture`.
#[test]
#[ignore = "measurement against PERF_BUDGET.md, not a CI check"]
fn measure_against_the_perf_budget() {
    let rig = rig_with(
        Services::default(),
        &LensSettings { max_runs_per_hour: 3_600, ..LensSettings::default() },
        2,
    );
    let spin = LensLimits::default().with_wall_timeout(MAX_WALL_TIMEOUT);
    let spinner = rig.load(rust_guest(), GrantedCaps::default(), spin);
    let report = rig.runtime.run(&spinner, command("spin"));
    assert_eq!(report.outcome, LensRunOutcome::Fuel);
    println!("default fuel {} ran out after {:?} of a tight loop", spin.fuel, report.duration);

    let dir = tempfile::tempdir().expect("tempdir");
    let id = LensId::from_raw(9);
    let key = lens_key(id);
    let wasm = rust_guest();
    let started = Instant::now();
    let _ = ComponentCache::new(dir.path())
        .expect("cache")
        .load_or_compile(&rig.engine, id, &key, wasm)
        .expect("compile");
    let compile = started.elapsed();

    let percentile = |samples: &mut Vec<Duration>, p: usize| {
        samples.sort();
        samples[(samples.len() * p / 100).min(samples.len() - 1)]
    };
    let settings = LensSettings { max_runs_per_hour: 3_600, ..LensSettings::default() };
    let mut cold = Vec::new();
    for _ in 0..20 {
        // Invocation to `handle` with the cache warm on disk: open the cache,
        // decrypt and deserialize, check imports, then a governed run.
        let started = Instant::now();
        let (component, outcome) = ComponentCache::new(dir.path())
            .expect("cache")
            .load_or_compile(&rig.engine, id, &key, wasm)
            .expect("load");
        assert_eq!(outcome, CacheOutcome::Hit);
        let lens = rig
            .engine
            .load(
                id,
                &component,
                GrantedCaps::default(),
                LensLimits::from_settings(&settings),
                false,
            )
            .expect("loads");
        assert_ok(&rig.runtime.run(&lens, command("clock")));
        cold.push(started.elapsed());
    }
    let lens = rig.load(wasm, GrantedCaps::default(), LensLimits::from_settings(&settings));
    let mut end_to_end = Vec::new();
    let mut in_store = Vec::new();
    for _ in 0..200 {
        let started = Instant::now();
        let report = rig.runtime.run(&lens, command("clock"));
        end_to_end.push(started.elapsed());
        assert_ok(&report);
        in_store.push(report.duration);
    }
    let (cold50, cold95) = (percentile(&mut cold, 50), percentile(&mut cold, 95));
    let (warm50, warm95) = (percentile(&mut end_to_end, 50), percentile(&mut end_to_end, 95));
    let (store50, store95) = (percentile(&mut in_store, 50), percentile(&mut in_store, 95));
    println!("component {} bytes; first compile {compile:?}", wasm.len());
    println!("cold start, cache warm on disk: p50 {cold50:?} p95 {cold95:?} (budget 150 ms)");
    println!("warm invocation, end to end: p50 {warm50:?} p95 {warm95:?} (budget 10 ms)");
    println!("  of which in the store: p50 {store50:?} p95 {store95:?}");
    assert!(cold95 < Duration::from_millis(150), "cold start p95 {cold95:?}");
    assert!(warm95 < Duration::from_millis(10), "warm invocation p95 {warm95:?}");
}
