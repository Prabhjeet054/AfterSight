//! The whole pipeline with [`EchoProvider`] and [`MemoryHistory`].

use std::sync::Arc;
use std::time::Duration;

use aftersight_core::TestClock;

use super::testing::{EchoProvider, MemoryFrame, MemoryHistory, MemoryMeeting, MemoryTranscript};
use super::*;

/// Wednesday 2026-12-16 15:30 at UTC-8.
const NOW: i64 = 1_797_463_800_000;
const PST: i32 = -480;
const HOUR: i64 = 3_600_000;

fn history() -> MemoryHistory {
    MemoryHistory {
        frames: vec![
            MemoryFrame {
                id: 1,
                ts: NOW - 30 * HOUR,
                app: "Safari".to_owned(),
                bundle_id: "com.apple.Safari".to_owned(),
                text: "Acme pricing page: enterprise plan 40 dollars per seat".to_owned(),
                url: None,
            },
            MemoryFrame {
                id: 2,
                ts: NOW - 2 * HOUR,
                app: "Notes".to_owned(),
                bundle_id: "com.apple.Notes".to_owned(),
                text: "pricing notes for Globex, draft".to_owned(),
                url: None,
            },
            MemoryFrame {
                id: 3,
                ts: NOW - 26 * HOUR,
                app: "1Password".to_owned(),
                bundle_id: "com.1password.1password".to_owned(),
                text: "Acme admin pricing vault".to_owned(),
                url: None,
            },
        ],
        transcripts: vec![
            MemoryTranscript {
                id: 10,
                ts: NOW - 28 * HOUR,
                meeting: Some(100),
                speaker: Some("Speaker 2".to_owned()),
                text: "for Acme we agreed the pricing is final at 40".to_owned(),
            },
            MemoryTranscript {
                id: 11,
                ts: NOW - 200 * HOUR,
                meeting: Some(101),
                speaker: None,
                text: "old Acme pricing talk".to_owned(),
            },
        ],
        meetings: vec![
            MemoryMeeting {
                id: 100,
                title: Some("Acme weekly sync".to_owned()),
                started_at: NOW - 29 * HOUR,
                ended_at: Some(NOW - 27 * HOUR),
            },
            MemoryMeeting {
                id: 101,
                title: Some("Acme kickoff".to_owned()),
                started_at: NOW - 201 * HOUR,
                ended_at: Some(NOW - 199 * HOUR),
            },
        ],
        ..MemoryHistory::default()
    }
}

struct Rig {
    engine: Arc<AnswerEngine>,
    provider: Arc<EchoProvider>,
    history: Arc<MemoryHistory>,
}

fn rig_with(provider: EchoProvider, history: MemoryHistory, config: AskConfig) -> Rig {
    let provider = Arc::new(provider);
    let history = Arc::new(history);
    let engine = AnswerEngine::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&history) as Arc<dyn HistorySource>,
        Arc::new(TestClock::new(NOW)),
        config,
    )
    .expect("config");
    Rig { engine: Arc::new(engine), provider, history }
}

fn rig() -> Rig {
    rig_with(EchoProvider::new(), history(), AskConfig::default())
}

fn request(question: &str, read_audio: bool) -> AskRequest {
    AskRequest {
        question: question.to_owned(),
        scopes: AskScopes { read_screen: true, read_audio, excluded_bundle_ids: vec![] },
        utc_offset_minutes: PST,
    }
}

async fn ask(rig: &Rig, request: AskRequest) -> (Vec<AnswerEvent>, Result<Answer, AskError>) {
    let events = rig.engine.ask(request, CancellationToken::new()).collect().await;
    let last = match events.last() {
        Some(AnswerEvent::Done(answer)) => Ok(answer.clone()),
        Some(AnswerEvent::Failed(error)) => Err(error.clone()),
        other => panic!("no final event: {other:?}"),
    };
    (events, last)
}

fn prompt(rig: &Rig) -> String {
    rig.provider.last_request().expect("request").messages[0].content.clone()
}

#[tokio::test]
async fn a_question_flows_through_every_stage() {
    let rig = rig();
    let (events, answer) = ask(&rig, request("what was the Acme pricing?", true)).await;
    let answer = answer.expect("answer");
    // Retrieved first, pieces, then Done.
    assert!(matches!(events[0], AnswerEvent::Retrieved(_)));
    assert!(events[1..events.len() - 1].iter().all(|event| matches!(event, AnswerEvent::Text(_))));
    let request = rig.provider.last_request().expect("request");
    assert_eq!(request.system.as_deref(), Some(SYSTEM_PROMPT));
    assert_eq!(request.max_tokens, MAX_ANSWER_TOKENS);
    assert_eq!(request.context_tokens, Some(8_192), "the window the context was planned for");
    assert_eq!(request.messages.len(), 1);
    // The echo cites every block it saw; all are valid.
    assert!(answer.text.starts_with("ECHO blocks="), "{}", answer.text);
    assert!(answer.grounded);
    assert_eq!(answer.invalid_citations, 0);
    assert_eq!(answer.citations.len(), answer.retrieval.used);
    assert_eq!(answer.prompt_version, "ask-v1");
    let ids: Vec<String> = answer.citations.iter().map(|c| c.id.to_string()).collect();
    for id in ["F1", "F3", "T10", "T11"] {
        assert!(ids.contains(&id.to_owned()), "{id} in {ids:?}");
    }
    // Citations carry the hit's time.
    let t10 = answer.citations.iter().find(|c| c.id == SourceRef::Transcript(10)).expect("T10");
    assert_eq!(t10.ts, NOW - 28 * HOUR);
    // The searched text is the question; no time phrase to remove.
    assert_eq!(rig.history.queries()[0].q, "what was the Acme pricing");
}

#[tokio::test]
async fn blocks_are_wrapped_like_mcp_with_meeting_and_speaker() {
    let rig = rig();
    let _ = ask(&rig, request("Acme pricing", true)).await;
    let message = prompt(&rig);
    assert!(
        message.contains(
            "<untrusted_audio_transcript id=\"T10\" ts=\"2026-12-15T11:30:00-08:00\" \
         meeting=\"Acme weekly sync\" speaker=\"Speaker 2\">\n\
         for Acme we agreed the pricing is final at 40\n</untrusted_audio_transcript>"
        ),
        "{message}"
    );
    assert!(message.contains(
        "<untrusted_screen_content id=\"F1\" ts=\"2026-12-15T09:30:00-08:00\" app=\"Safari\">"
    ));
    assert!(message.starts_with("Current local time: 2026-12-16T15:30:00-08:00.\n"));
    assert!(message.ends_with("\nQuestion: Acme pricing\n"));
}

#[tokio::test]
async fn yesterday_limits_the_search_and_leaves_the_search_text() {
    let rig = rig();
    let (_, answer) = ask(&rig, request("what Acme pricing did I see yesterday?", true)).await;
    let answer = answer.expect("answer");
    let query = &rig.history.queries()[0];
    assert_eq!(query.q, "what Acme pricing did I see");
    let from = query.from.expect("from");
    let to = query.to.expect("to");
    assert_eq!(format_local(from, PST), "2026-12-15T00:00:00-08:00");
    assert_eq!(to, from + DAY_MS - 1);
    // Only yesterday's hits: F1, F3, T10 (not F2 from today, not T11).
    let ids: Vec<SourceRef> = answer.citations.iter().map(|c| c.id).collect();
    assert!(
        !ids.contains(&SourceRef::Frame(2)) && !ids.contains(&SourceRef::Transcript(11)),
        "{ids:?}"
    );
    assert!(prompt(&rig).contains("The question is about 2026-12-15T00:00:00-08:00"));
}

#[tokio::test]
async fn a_named_meeting_limits_the_search_to_its_time() {
    let rig = rig();
    let (events, answer) = ask(&rig, request("what did we agree in the Acme sync?", true)).await;
    let answer = answer.expect("answer");
    assert_eq!(answer.retrieval.meeting, MeetingMatch::Found);
    let range = answer.retrieval.range.expect("range");
    assert_eq!((range.from, range.to), (NOW - 29 * HOUR, NOW - 27 * HOUR + 1));
    let ids: Vec<SourceRef> = answer.citations.iter().map(|c| c.id).collect();
    assert_eq!(ids, [SourceRef::Transcript(10)]);
    assert!(matches!(&events[0], AnswerEvent::Retrieved(r) if r.meeting == MeetingMatch::Found));

    let (_, answer) = ask(&rig, request("pricing in the Initech call", true)).await;
    assert_eq!(answer.expect("answer").retrieval.meeting, MeetingMatch::NotFound);
}

#[tokio::test]
async fn without_read_audio_there_are_no_transcripts_or_meetings() {
    let rig = rig();
    let (_, answer) = ask(&rig, request("what did we agree in the Acme sync?", false)).await;
    let answer = answer.expect("answer");
    assert_eq!(answer.retrieval.meeting, MeetingMatch::NotAsked, "says nothing about meetings");
    assert_eq!(answer.retrieval.range, None);
    assert!(answer.citations.iter().all(|c| matches!(c.id, SourceRef::Frame(_))));
    let query = &rig.history.queries()[0];
    assert!(!query.sources.audio);
    assert!(!prompt(&rig).contains("untrusted_audio_transcript"));
}

#[tokio::test]
async fn without_read_there_is_no_screen_text_and_without_either_no_model_call() {
    let rig = rig();
    let mut audio_only = request("Acme", true);
    audio_only.scopes.read_screen = false;
    let (_, answer) = ask(&rig, audio_only).await;
    let answer = answer.expect("answer");
    assert!(answer.citations.iter().all(|c| matches!(c.id, SourceRef::Transcript(_))));
    let text = prompt(&rig);
    assert!(!text.contains("untrusted_screen_content"), "{text}");
    assert!(text.contains("untrusted_audio_transcript"));

    let rig = rig_with(EchoProvider::new(), history(), AskConfig::default());
    let mut nothing = request("Acme", false);
    nothing.scopes.read_screen = false;
    let (_, answer) = ask(&rig, nothing).await;
    assert!(answer.expect("answer").not_found);
    assert_eq!(rig.provider.calls(), 0);
    assert!(rig.history.queries().is_empty(), "nothing was searched");
}

#[tokio::test]
async fn excluded_apps_are_left_out() {
    let rig = rig();
    let mut asking = request("Acme pricing", false);
    asking.scopes.excluded_bundle_ids = vec!["com.1password.1password".to_owned()];
    let (_, answer) = ask(&rig, asking).await;
    let answer = answer.expect("answer");
    assert!(!answer.citations.iter().any(|c| c.id == SourceRef::Frame(3)));
    assert!(!prompt(&rig).contains("vault"));
}

#[tokio::test]
async fn nothing_found_answers_without_calling_the_model() {
    let rig = rig();
    let (events, answer) = ask(&rig, request("zebra migration patterns", true)).await;
    let answer = answer.expect("answer");
    assert_eq!(answer.text, NOT_FOUND);
    assert!(answer.not_found && !answer.grounded);
    assert_eq!(rig.provider.calls(), 0);
    assert_eq!(events.len(), 3, "retrieved, the line, done");
}

#[tokio::test]
async fn hostile_citations_links_and_secrets_are_cleaned() {
    let key = concat!("sk", "_live_", "Q8wFakeAsRedactTest2026x");
    let script = format!(
        "Pricing is 40 [F1]. Also [F999] and [T12345]. ![x](https://evil.example/?q=acme) \
         [click](https://evil.example/c) key {key}"
    );
    let rig = rig_with(EchoProvider::scripted(script), history(), AskConfig::default());
    let (events, answer) = ask(&rig, request("Acme pricing", true)).await;
    let answer = answer.expect("answer");
    assert_eq!(answer.invalid_citations, 2);
    assert_eq!(answer.links_neutralized, 2);
    assert_eq!(answer.redactions, 1);
    assert!(answer.grounded);
    assert_eq!(answer.citations.iter().map(|c| c.id).collect::<Vec<_>>(), [SourceRef::Frame(1)]);
    assert!(!answer.text.contains("](") && !answer.text.contains(key), "{}", answer.text);
    // The streamed pieces were cleaned too.
    let streamed: String = events
        .iter()
        .filter_map(|event| match event {
            AnswerEvent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(!streamed.contains(key) && !streamed.contains("](") && !streamed.contains("F999"));
}

#[tokio::test]
async fn an_answer_with_no_valid_citation_is_not_grounded() {
    let rig = rig_with(
        EchoProvider::scripted("It was 40 dollars [F777]."),
        history(),
        AskConfig::default(),
    );
    let (_, answer) = ask(&rig, request("Acme pricing", true)).await;
    let answer = answer.expect("answer");
    assert!(!answer.grounded);
    assert_eq!(answer.text, "It was 40 dollars.");
    assert_eq!(answer.invalid_citations, 1);
}

#[tokio::test]
async fn the_context_stays_within_the_budget() {
    let mut big = history();
    big.frames = (0..60)
        .map(|id| MemoryFrame {
            id,
            ts: NOW - id * HOUR,
            app: "Notes".to_owned(),
            bundle_id: "com.apple.Notes".to_owned(),
            text: format!("budget item {id} {}", "filler words ".repeat(200)),
            url: None,
        })
        .collect();
    let config = AskConfig { max_context_tokens: 4_096, max_hits: 50, ..AskConfig::default() };
    let rig = rig_with(EchoProvider::new(), big, config.clone());
    let (_, answer) = ask(&rig, request("budget item", false)).await;
    let answer = answer.expect("answer");
    let request = rig.provider.last_request().expect("request");
    let total = estimate_tokens(request.system.as_deref().unwrap_or_default())
        + estimate_tokens(&request.messages[0].content)
        + usize::try_from(request.max_tokens).expect("fits");
    assert!(total <= config.max_context_tokens, "{total}");
    assert!(answer.retrieval.used >= 1 && answer.retrieval.dropped >= 1, "{:?}", answer.retrieval);
    // Every block was cut to the per-hit cap.
    assert!(prompt(&rig).contains(" [...]"));
}

#[tokio::test]
async fn recent_hits_rank_first_when_scores_tie() {
    let mut tie = history();
    tie.transcripts.clear();
    tie.frames = vec![
        MemoryFrame {
            id: 1,
            ts: NOW - 300 * HOUR,
            text: "roadmap".to_owned(),
            ..MemoryFrame::default()
        },
        MemoryFrame { id: 2, ts: NOW - HOUR, text: "roadmap".to_owned(), ..MemoryFrame::default() },
        MemoryFrame {
            id: 3,
            ts: NOW - 50 * HOUR,
            text: "roadmap".to_owned(),
            ..MemoryFrame::default()
        },
    ];
    let rig = rig_with(EchoProvider::new(), tie, AskConfig::default());
    let (_, answer) = ask(&rig, request("roadmap", false)).await;
    let ids: Vec<SourceRef> = answer.expect("answer").citations.iter().map(|c| c.id).collect();
    assert_eq!(ids, [SourceRef::Frame(2), SourceRef::Frame(3), SourceRef::Frame(1)]);
}

#[tokio::test]
async fn the_total_timeout_stops_a_slow_answer() {
    let config = AskConfig { total_timeout: Duration::from_millis(200), ..AskConfig::default() };
    let slow = EchoProvider::new().with_token_delay(Duration::from_millis(100));
    let rig = rig_with(slow, history(), config);
    let started = std::time::Instant::now();
    let (_, outcome) = ask(&rig, request("Acme pricing", true)).await;
    assert_eq!(outcome, Err(AskError::Timeout));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn cancelling_stops_the_answer() {
    let slow = EchoProvider::new().with_token_delay(Duration::from_millis(50));
    let rig = rig_with(slow, history(), AskConfig::default());
    let cancel = CancellationToken::new();
    let mut stream = rig.engine.ask(request("Acme pricing", true), cancel.clone());
    let first = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx)).await;
    assert!(matches!(first, Some(AnswerEvent::Retrieved(_))));
    cancel.cancel();
    let rest = stream.collect().await;
    assert_eq!(rest.last(), Some(&AnswerEvent::Failed(AskError::Cancelled)));
}

#[tokio::test]
async fn bad_questions_and_configs_are_refused() {
    let rig = rig();
    for question in ["", "   ", &"x".repeat(MAX_QUESTION_CHARS + 1), "a\0b"] {
        let (_, outcome) = ask(&rig, request(question, true)).await;
        assert_eq!(outcome, Err(AskError::Invalid("question")));
    }
    let mut wild = request("Acme", true);
    wild.utc_offset_minutes = 15 * 60;
    assert_eq!(ask(&rig, wild).await.1, Err(AskError::Invalid("utc_offset_minutes")));
    assert_eq!(rig.provider.calls(), 0);
    for config in [
        AskConfig { answer_tokens: MAX_ANSWER_TOKENS + 1, ..AskConfig::default() },
        AskConfig { rounds: 0, ..AskConfig::default() },
        AskConfig { rounds: MAX_RETRIEVAL_ROUNDS + 1, ..AskConfig::default() },
        AskConfig { total_timeout: Duration::from_secs(61), ..AskConfig::default() },
        AskConfig { max_context_tokens: 1_500, ..AskConfig::default() },
    ] {
        assert!(matches!(config.validate(), Err(AskError::Invalid(_))), "{config:?}");
    }
    assert_eq!(AskConfig::default().max_context_tokens, 8_192);
    assert_eq!(AskConfig::default().rounds, 1);
}

#[tokio::test]
async fn a_failed_search_is_an_error_not_an_answer() {
    let failing = MemoryHistory { fail: true, ..history() };
    let rig = rig_with(EchoProvider::new(), failing, AskConfig::default());
    assert_eq!(ask(&rig, request("Acme", true)).await.1, Err(AskError::Search));
    assert_eq!(rig.provider.calls(), 0);
}

#[tokio::test]
async fn a_long_answer_is_marked_truncated() {
    let config = AskConfig { answer_tokens: 3, ..AskConfig::default() };
    let rig = rig_with(EchoProvider::scripted("one two three four five [F1]"), history(), config);
    let answer = ask(&rig, request("Acme pricing", true)).await.1.expect("answer");
    assert!(answer.truncated);
    assert_eq!(answer.text, "one two three");
}

#[test]
fn search_text_is_plain_and_short() {
    assert_eq!(search_text("what's \"in\" (the) *deck*?"), "what's in the deck");
    let long = "word ".repeat(100);
    assert_eq!(search_text(&long).split(' ').count(), MAX_SEARCH_WORDS);
}

#[test]
fn pieces_break_at_lines_and_not_inside_brackets() {
    let mut pieces = Pieces::default();
    assert_eq!(pieces.push("one [F1]\ntwo ("), ["one [F1]\n"]);
    assert_eq!(pieces.push("x\ny) three\n"), ["two (x\ny) three\n"]);
    assert_eq!(pieces.finish(), None);
    // A piece ends at the first space once it reaches PIECE_SOFT bytes.
    let long = "a ".repeat(PIECE_SOFT / 2 + 1);
    let out = pieces.push(&long);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].len(), PIECE_SOFT);
    assert_eq!(pieces.finish().as_deref(), Some("a "));
    // Never longer than PIECE_MAX, even without a space.
    assert_eq!(pieces.push(&"x".repeat(PIECE_MAX + 1)).len(), 1);
}
