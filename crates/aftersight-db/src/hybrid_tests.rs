//! Hybrid search over a real `SQLCipher` database: keyword, semantic and
//! fused lists, filters under each semantic plan, scope by source,
//! degradation, snippets, and keyset pages.

use std::collections::HashSet;
use std::path::Path;

use aftersight_core::{AppId, AudioChunkId, MeetingId, SegmentId, SpeakerId};

use crate::hybrid::{
    plan_semantic, semantic_snippet, semantic_with, terms, Filters, SemanticPlan, PREFILTER_MAX,
};
use crate::index_tests::{open, vector, CAP, HOUR, T0};
use crate::rows::{
    AudioChunkWrite, ChunkSpeakerWrite, ChunkTranscriptWrite, SpeakerRef, SpeakerSource,
    TranscriptWrite,
};
use crate::{
    CaptureDb, ChunkBatch, DbError, Degraded, FrameWrite, HitSource, HybridPage, HybridQuery,
    HybridSnapshot, IndexSource, MatchedBy, MeetingReason, MeetingStart, NewChunk, QueryVector,
    SearchMode, SearchSources, TextSource,
};

const MODEL: &str = "model-a";
const DEVICE: &str = "5d8f0e1c2b3a49586776a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

struct World {
    db: CaptureDb,
    notes: AppId,
    mail: AppId,
}

async fn world(dir: &Path) -> World {
    let db = open(dir);
    let notes = db.writer().upsert_app("com.example.notes", "Notes").await.expect("app");
    let mail = db.writer().upsert_app("com.example.mail", "Mail").await.expect("app");
    World { db, notes, mail }
}

/// Frames `(ts, app, text)`, queued together. Returns their ids in order.
async fn frames(db: &CaptureDb, rows: &[(i64, AppId, &str)]) -> Vec<i64> {
    let mut segments: Vec<(i64, SegmentId)> = Vec::new();
    let mut pending = Vec::new();
    for (ts, app, text) in rows {
        let hour = ts - ts.rem_euclid(HOUR);
        let segment = if let Some((_, segment)) = segments.iter().find(|(h, _)| *h == hour) {
            *segment
        } else {
            let segment = db.writer().segment_for(*ts).await.expect("segment");
            segments.push((hour, segment));
            segment
        };
        let write = FrameWrite {
            id: None,
            ts: *ts,
            segment_id: segment,
            monitor_id: 1,
            app_id: *app,
            window_title: Some("Plan".to_owned()),
            url: None,
            media_path: None,
            phash: None,
            text_source: TextSource::Ax,
            redaction_count: 0,
            text: (*text).to_owned(),
        };
        pending.push(db.writer().try_insert_frame(write).expect("queue"));
    }
    let mut ids = Vec::new();
    for reply in pending {
        ids.push(reply.await.expect("reply").expect("frame").as_raw());
    }
    ids
}

/// A meeting from `start` with segments `(text, speaker ordinal)`, 10 s
/// apart. Returns the meeting, the transcript ids, and the speakers.
async fn meeting(
    db: &CaptureDb,
    start: i64,
    segments: &[(&str, usize)],
) -> (MeetingId, Vec<i64>, Vec<SpeakerId>) {
    let writer = db.writer();
    let device = writer.upsert_audio_device(DEVICE, "mic", start).await.expect("device");
    let meeting = writer
        .start_meeting(MeetingStart {
            app_bundle_id: Some("us.zoom.xos".to_owned()),
            title: Some("Sync".to_owned()),
            started_at: start,
            reason: MeetingReason::App,
            consent_ack_id: None,
        })
        .await
        .expect("meeting");
    let segment = writer.open_audio_segment_key(start).await.expect("hour").segment_id;
    let id = start / 1_000 % 1_000_000;
    let chunk = writer
        .try_insert_audio_chunk(AudioChunkWrite {
            id: AudioChunkId::from_raw(id),
            device_id: device,
            segment_id: segment,
            start_ts: start,
            end_ts: start + 600_000,
            media_path: ["audio/x/", &id.to_string(), ".asm"].concat(),
            vad_speech_ms: 8_000,
            meeting_id: Some(meeting.as_raw()),
            vad_spans: Vec::new(),
        })
        .expect("queue")
        .await
        .expect("reply")
        .expect("chunk");
    let speakers = (1..=2)
        .map(|ordinal| ChunkSpeakerWrite {
            speaker: SpeakerRef::Scoped { scope: id, ordinal },
            meeting: Some(meeting),
            source: SpeakerSource::Mic,
            is_self: false,
            remembered: false,
            embedding: None,
        })
        .collect();
    let transcript_rows = segments
        .iter()
        .zip(0_i64..)
        .map(|((text, speaker), i)| TranscriptWrite {
            start_ts: start + i * 10_000,
            end_ts: start + i * 10_000 + 9_000,
            text: (*text).to_owned(),
            avg_logprob: None,
            redaction_count: 0,
            speaker: Some(*speaker),
            speaker_confidence: Some(1.0),
        })
        .collect();
    let ids = writer
        .insert_transcript(ChunkTranscriptWrite {
            chunk,
            engine: "whisper",
            model_id: "whisper-small".into(),
            segments: transcript_rows,
            speakers,
        })
        .await
        .expect("transcript");
    let first = ids[0];
    let speakers = db
        .reader()
        .read(move |conn| {
            let mut statement = conn
                .prepare(
                    "SELECT DISTINCT speaker_id FROM diarization_turns
                     WHERE transcript_id >= ?1 ORDER BY speaker_id",
                )
                .map_err(|_| DbError::Operation)?;
            let rows = statement
                .query_map([first], |row| row.get::<_, i64>(0))
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|_| DbError::Operation);
            rows
        })
        .await
        .expect("speakers");
    (meeting, ids, speakers.into_iter().map(SpeakerId::from).collect())
}

/// One chunk per `(source, members, ts, text)` and a vector for each from
/// `seeds`. Returns the chunk ids in order.
async fn index(
    db: &CaptureDb,
    chunks: &[(IndexSource, Vec<i64>, i64, String)],
    seeds: &[u32],
) -> Vec<i64> {
    let batch = ChunkBatch {
        chunks: chunks
            .iter()
            .map(|(source, members, ts, text)| NewChunk {
                source: *source,
                ts: *ts,
                text: text.clone(),
                token_count: 8,
                members: members.clone(),
                join: None,
            })
            .collect(),
        frames_done: None,
        transcripts_done: None,
    };
    db.writer().index_chunks(batch).await.expect("chunks");
    let mut ids = Vec::new();
    for (source, members, _, _) in chunks {
        let (source, member) = (source.as_str(), members[0]);
        let id: i64 = db
            .reader()
            .read(move |conn| {
                conn.query_row(
                    "SELECT max(chunk_id) FROM chunk_members WHERE source = ?1 AND source_id = ?2",
                    rusqlite::params![source, member],
                    |row| row.get(0),
                )
                .map_err(|_| DbError::Operation)
            })
            .await
            .expect("chunk id");
        ids.push(id);
    }
    let vectors: Vec<(i64, Vec<f32>)> =
        ids.iter().zip(seeds).map(|(id, seed)| (*id, vector(*seed))).collect();
    for part in vectors.chunks(crate::MAX_VECTORS_PER_WRITE) {
        db.writer().index_vectors(MODEL, part.to_vec(), T0, CAP).await.expect("vectors");
    }
    ids
}

fn frame_chunk(id: i64, ts: i64, body: &str) -> (IndexSource, Vec<i64>, i64, String) {
    (IndexSource::Frame, vec![id], ts, ["Notes — Plan\n", body].concat())
}

#[allow(clippy::unnecessary_wraps)] // Passed where an `Option` is expected.
fn query_vector(seed: u32) -> Option<QueryVector> {
    Some(QueryVector { model: MODEL.to_owned(), vector: vector(seed) })
}

fn query(q: &str, mode: SearchMode) -> HybridQuery {
    HybridQuery { mode: Some(mode), sources: SearchSources::ALL, limit: 50, ..HybridQuery::new(q) }
}

fn keys(page: &HybridPage) -> Vec<(HitSource, i64)> {
    page.hits.iter().map(|hit| (hit.source, hit.id)).collect()
}

#[tokio::test]
async fn keyword_mode_ranks_each_source_by_bm25_and_fuses_them_by_rank() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids = frames(
        &w.db,
        &[
            (T0, w.notes, "invoice invoice invoice totals"),
            (T0 + 1_000, w.notes, "an invoice among many other unrelated words here"),
            (T0 + 2_000, w.mail, "nothing relevant at all"),
        ],
    )
    .await;
    let (_, transcripts, _) =
        meeting(&w.db, T0 + HOUR, &[("the invoice fix ships on friday", 0), ("ok", 1)]).await;

    let page =
        w.db.reader()
            .hybrid_search(query("invoice", SearchMode::Keyword), None)
            .await
            .expect("search");
    assert_eq!((page.mode, page.degraded), (SearchMode::Keyword, None));
    // Each list's first hit scores 1/61; the newer (the transcript) goes first.
    assert_eq!(
        keys(&page),
        vec![
            (HitSource::Transcript, transcripts[0]),
            (HitSource::Frame, ids[0]),
            (HitSource::Frame, ids[1]),
        ]
    );
    assert!((page.hits[0].score - 1.0 / 61.0).abs() < 1e-12);
    assert!((page.hits[1].score - page.hits[0].score).abs() < 1e-12);
    assert!(page.hits.iter().all(|hit| hit.matched_by == [MatchedBy::Keyword]));
    assert!(page.hits[0].snippet.contains("invoice fix"));
    assert_eq!(page.hits[0].end_ts, Some(T0 + HOUR + 9_000));
    assert!(page.hits[0].meeting.is_some() && page.hits[0].speaker.is_some());
    assert_eq!(page.hits[1].app.as_deref(), Some("Notes"));
    assert_eq!(page.hits[1].bundle_id.as_deref(), Some("com.example.notes"));
    assert_eq!(page.hits[1].window_title.as_deref(), Some("Plan"));

    let screen =
        HybridQuery { sources: SearchSources::SCREEN, ..query("invoice", SearchMode::Keyword) };
    let page = w.db.reader().hybrid_search(screen, None).await.expect("search");
    assert_eq!(keys(&page), vec![(HitSource::Frame, ids[0]), (HitSource::Frame, ids[1])]);
}

#[tokio::test]
async fn semantic_and_hybrid_find_by_vector_and_fuse_with_keyword() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let long = [
        "lorem ipsum dolor sit amet consectetur adipiscing elit sed do eiusmod tempor ".repeat(4),
        "the billing release is planned for friday after the review ".to_owned(),
        "ut enim ad minim veniam quis nostrud exercitation ullamco laboris ".repeat(4),
    ]
    .concat();
    let ids = frames(
        &w.db,
        &[
            (T0, w.notes, "release checklist for the billing service"),
            (T0 + 1_000, w.notes, long.as_str()),
            (T0 + 2_000, w.notes, "unrelated grocery list"),
        ],
    )
    .await;
    let chunks = index(
        &w.db,
        &[
            frame_chunk(ids[0], T0, "release checklist for the billing service"),
            frame_chunk(ids[1], T0 + 1_000, &long),
            frame_chunk(ids[2], T0 + 2_000, "unrelated grocery list"),
        ],
        &[1, 2, 3],
    )
    .await;
    assert_eq!(chunks.len(), 3);

    // Semantic: the frame whose vector is the query vector comes first, and
    // its snippet is the 32-word window with the query's words.
    let page = w
        .db
        .reader()
        .hybrid_search(query("when is the billing release", SearchMode::Semantic), query_vector(2))
        .await
        .expect("semantic");
    assert_eq!((page.mode, page.degraded), (SearchMode::Semantic, None));
    assert_eq!(page.hits.len(), 3, "every vector is a candidate");
    assert_eq!(keys(&page)[0], (HitSource::Frame, ids[1]));
    assert_eq!(page.hits[0].matched_by, [MatchedBy::Semantic]);
    let snippet = &page.hits[0].snippet;
    assert!(snippet.starts_with('…') && snippet.ends_with('…'), "{snippet}");
    assert!(snippet.contains("billing release is planned for friday"), "{snippet}");
    assert!(!snippet.contains("Notes — Plan"), "the header is not part of the snippet");

    // Hybrid: "billing" is a keyword hit on frames 0 and 1 (0 first: it is
    // shorter), and frame 1 is the nearest vector. Found by both lists,
    // they outrank the semantic-only frame 2; at equal scores the newer wins.
    let page =
        w.db.reader()
            .hybrid_search(query("billing", SearchMode::Hybrid), query_vector(2))
            .await
            .expect("hybrid");
    assert_eq!(page.mode, SearchMode::Hybrid);
    assert_eq!(keys(&page)[0], (HitSource::Frame, ids[1]));
    assert_eq!(page.hits[0].matched_by, [MatchedBy::Keyword, MatchedBy::Semantic]);
    assert_eq!(page.hits[1].matched_by, [MatchedBy::Keyword, MatchedBy::Semantic]);
    assert!(page.hits[0].score >= page.hits[1].score);
    assert_eq!(page.hits[2].id, ids[2]);
    assert!(page.hits[1].score > page.hits[2].score);
    let grocery = &page.hits[2];
    assert_eq!(grocery.matched_by, [MatchedBy::Semantic]);
    assert_eq!(grocery.snippet, "unrelated grocery list", "a short chunk is shown whole");

    // alpha 0: keyword only; alpha 1: semantic only.
    let keyword_only = HybridQuery { alpha: 0.0, ..query("billing", SearchMode::Hybrid) };
    let page =
        w.db.reader().hybrid_search(keyword_only.clone(), query_vector(2)).await.expect("alpha 0");
    let no_vector =
        w.db.reader().hybrid_search(keyword_only, None).await.expect("alpha 0, no vector");
    assert_eq!(
        (no_vector.mode, no_vector.degraded),
        (SearchMode::Hybrid, None),
        "no vector needed"
    );
    assert_eq!(keys(&no_vector), keys(&page));
    assert!(page.hits.iter().all(|hit| hit.matched_by == [MatchedBy::Keyword]));
    assert_eq!(page.hits.len(), 2);
    let semantic_only = HybridQuery { alpha: 1.0, ..query("billing", SearchMode::Hybrid) };
    let page = w.db.reader().hybrid_search(semantic_only, query_vector(2)).await.expect("alpha 1");
    assert!(page.hits.iter().all(|hit| hit.matched_by == [MatchedBy::Semantic]));
    assert_eq!(page.hits.len(), 3);
}

#[tokio::test]
async fn without_a_usable_vector_it_runs_keyword_only_and_says_so() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids = frames(&w.db, &[(T0, w.notes, "invoice totals")]).await;
    let reader = w.db.reader();

    // No vectors yet: the index has no model, so any query vector is unusable.
    for mode in [SearchMode::Semantic, SearchMode::Hybrid] {
        let page = reader.hybrid_search(query("invoice", mode), query_vector(1)).await.expect("ok");
        assert_eq!(
            (page.mode, page.degraded),
            (SearchMode::Keyword, Some(Degraded::SemanticUnavailable))
        );
        assert_eq!(keys(&page), vec![(HitSource::Frame, ids[0])]);
    }
    index(&w.db, &[frame_chunk(ids[0], T0, "invoice totals")], &[1]).await;
    for (mode, vector) in [
        (SearchMode::Hybrid, None),
        (SearchMode::Semantic, None),
        (SearchMode::Hybrid, Some(QueryVector { model: "model-b".to_owned(), vector: vector(1) })),
    ] {
        let page = reader.hybrid_search(query("invoice", mode), vector).await.expect("ok");
        assert_eq!(page.degraded, Some(Degraded::SemanticUnavailable), "{mode:?}");
        assert_eq!(page.hits[0].matched_by, [MatchedBy::Keyword]);
    }
    assert_eq!(Degraded::SemanticUnavailable.as_str(), "semantic_unavailable");
    let page = reader.hybrid_search(query("invoice", SearchMode::Keyword), None).await.expect("ok");
    assert_eq!(page.degraded, None, "keyword was asked for");
    // Mode absent means hybrid.
    let default = HybridQuery { mode: None, ..query("invoice", SearchMode::Keyword) };
    let page = reader.hybrid_search(default, query_vector(1)).await.expect("ok");
    assert_eq!((page.mode, page.degraded), (SearchMode::Hybrid, None));
}

#[tokio::test]
async fn screen_only_never_returns_a_transcript_in_any_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids = frames(&w.db, &[(T0, w.notes, "budget review notes")]).await;
    let (_, transcripts, _) =
        meeting(&w.db, T0 + HOUR, &[("budget budget budget review", 0)]).await;
    index(
        &w.db,
        &[
            frame_chunk(ids[0], T0, "budget review notes"),
            (
                IndexSource::Transcript,
                vec![transcripts[0]],
                T0 + HOUR,
                "budget budget budget review".to_owned(),
            ),
        ],
        &[1, 2],
    )
    .await;
    for mode in [SearchMode::Keyword, SearchMode::Semantic, SearchMode::Hybrid] {
        // The transcript is the best keyword match and its vector is the query.
        let all =
            w.db.reader().hybrid_search(query("budget", mode), query_vector(2)).await.expect("all");
        assert!(all.hits.iter().any(|hit| hit.source == HitSource::Transcript), "{mode:?}");
        let screen = HybridQuery { sources: SearchSources::SCREEN, ..query("budget", mode) };
        let page = w.db.reader().hybrid_search(screen, query_vector(2)).await.expect("screen");
        assert_eq!(keys(&page), vec![(HitSource::Frame, ids[0])], "{mode:?}");
        let none = HybridQuery {
            sources: SearchSources { screen: false, audio: false },
            ..query("budget", mode)
        };
        let page = w.db.reader().hybrid_search(none, query_vector(2)).await.expect("none");
        assert_eq!(page.hits.len(), 0, "{mode:?}");
    }
}

fn filters(
    screen: bool,
    audio: bool,
    from: i64,
    to: i64,
    app: Option<&str>,
    speaker: Option<i64>,
) -> Filters {
    Filters {
        // As `run_in`: a speaker filter leaves no frames.
        screen: i64::from(screen && speaker.is_none()),
        audio: i64::from(audio),
        from,
        to,
        app: app.map(str::to_owned),
        speaker,
        snapshot: HybridSnapshot { frames: i64::MAX, transcripts: i64::MAX, chunks: i64::MAX },
    }
}

#[tokio::test]
async fn filters_hold_under_every_semantic_plan() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let rows: Vec<(i64, AppId, String)> = (0..60)
        .map(|i| {
            (
                T0 + i * 60_000,
                if i % 3 == 0 { w.mail } else { w.notes },
                ["row ", &i.to_string()].concat(),
            )
        })
        .collect();
    let borrowed: Vec<(i64, AppId, &str)> =
        rows.iter().map(|(ts, app, text)| (*ts, *app, text.as_str())).collect();
    let ids = frames(&w.db, &borrowed).await;
    let chunks: Vec<_> =
        rows.iter().zip(&ids).map(|((ts, _, text), id)| frame_chunk(*id, *ts, text)).collect();
    let seeds: Vec<u32> = (1..=60).collect();
    index(&w.db, &chunks, &seeds).await;
    let (_, transcripts, speakers) =
        meeting(&w.db, T0 + 2 * HOUR, &[("first said", 0), ("second said", 1), ("first again", 0)])
            .await;
    index(
        &w.db,
        &transcripts
            .iter()
            .map(|id| (IndexSource::Transcript, vec![*id], T0 + 2 * HOUR, "said".to_owned()))
            .collect::<Vec<_>>(),
        &[101, 102, 103],
    )
    .await;

    let mail_window = filters(true, true, T0 + 10 * 60_000, T0 + 40 * 60_000, Some("Mail"), None);
    let expected: HashSet<i64> = (10..=40).filter(|i| i % 3 == 0).map(|i| ids[i]).collect();
    let speaker = filters(true, true, i64::MIN, i64::MAX, None, Some(speakers[0].as_raw()));
    let reader = w.db.reader();
    let results = reader
        .read(move |conn| {
            let mut out = Vec::new();
            for f in [&mail_window, &speaker] {
                let chosen = plan_semantic(conn, f, 400, 63)?;
                let mut lists = Vec::new();
                for plan in
                    [SemanticPlan::Prefilter { k: 400 }, SemanticPlan::Postfilter { k: 4_096 }]
                {
                    lists.push(semantic_with(conn, plan, &vector(13), f, 400, &HashSet::new())?);
                }
                let ids: Vec<Vec<(HitSource, i64)>> = lists
                    .iter()
                    .map(|list| list.iter().map(|r| (r.key.source, r.key.id)).collect())
                    .collect();
                out.push((chosen, ids));
            }
            let unfiltered =
                plan_semantic(conn, &filters(true, true, i64::MIN, i64::MAX, None, None), 400, 63)?;
            let unknown = plan_semantic(
                conn,
                &filters(true, true, i64::MIN, i64::MAX, Some("nope"), None),
                400,
                63,
            )?;
            Ok((out, unfiltered, unknown))
        })
        .await
        .expect("plans");
    let (out, unfiltered, unknown) = results;
    assert_eq!(unfiltered, SemanticPlan::Plain { k: 464 });
    assert_eq!(unknown, SemanticPlan::Nothing);
    const { assert!(PREFILTER_MAX >= 1_000) };
    let (chosen, lists) = &out[0];
    assert_eq!(*chosen, SemanticPlan::Prefilter { k: 400 });
    assert_eq!(lists[0], lists[1], "pre- and post-filter give the same list");
    let found: HashSet<i64> = lists[0].iter().map(|(_, id)| *id).collect();
    assert_eq!(found, expected, "Mail frames between minutes 10 and 40 only");
    assert_eq!(lists[0][0], (HitSource::Frame, ids[12]), "seed 13 is frame 12's vector");
    let (_, lists) = &out[1];
    assert_eq!(lists[0], lists[1]);
    let mut found: Vec<i64> = lists[0].iter().map(|(_, id)| *id).collect();
    found.sort_unstable();
    assert_eq!(found, vec![transcripts[0], transcripts[2]], "speaker 0's turns, no frames");
}

#[tokio::test]
async fn representatives_are_the_newest_merged_frame_and_the_best_matching_segment() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids =
        frames(&w.db, &[(T0, w.notes, "same screen"), (T0 + 5_000, w.notes, "same screen")]).await;
    let (_, transcripts, _) = meeting(
        &w.db,
        T0 + HOUR,
        &[("hello everyone", 0), ("the invoice fix ships friday", 0), ("any questions", 0)],
    )
    .await;
    index(
        &w.db,
        &[
            (IndexSource::Frame, ids.clone(), T0 + 5_000, "Notes — Plan\nsame screen".to_owned()),
            (
                IndexSource::Transcript,
                transcripts.clone(),
                T0 + HOUR,
                "hello everyone the invoice fix ships friday any questions".to_owned(),
            ),
        ],
        &[1, 2],
    )
    .await;
    let page =
        w.db.reader()
            .hybrid_search(
                query("when does the invoice fix ship", SearchMode::Semantic),
                query_vector(2),
            )
            .await
            .expect("semantic");
    assert_eq!(
        keys(&page),
        vec![(HitSource::Transcript, transcripts[1]), (HitSource::Frame, ids[1])]
    );
    // A paraphrase sharing no word: the segment with the most words, not the
    // first line of the turn.
    let page =
        w.db.reader()
            .hybrid_search(query("billing bug release date", SearchMode::Semantic), query_vector(2))
            .await
            .expect("paraphrase");
    assert_eq!(keys(&page)[0], (HitSource::Transcript, transcripts[1]));
}

#[tokio::test]
async fn pages_are_one_order_with_no_duplicates_or_gaps_and_ignore_new_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let texts: Vec<String> =
        (0..120).map(|i| ["alpha ", &"beta ".repeat(i % 9), &i.to_string()].concat()).collect();
    let rows: Vec<(i64, AppId, &str)> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| (T0 + i64::try_from(i).expect("small") * 1_000, w.notes, text.as_str()))
        .collect();
    let ids = frames(&w.db, &rows).await;
    let chunks: Vec<_> =
        rows.iter().zip(&ids).map(|((ts, _, text), id)| frame_chunk(*id, *ts, text)).collect();
    index(&w.db, &chunks, &(1..=120).collect::<Vec<u32>>()).await;

    let whole = HybridQuery { limit: 200, ..query("alpha", SearchMode::Hybrid) };
    let whole = w.db.reader().hybrid_search(whole, query_vector(7)).await.expect("whole");
    assert_eq!(whole.hits.len(), 120);
    assert!(whole.next.is_none());

    let mut paged = Vec::new();
    let mut cursor = None;
    for page_number in 0.. {
        if page_number == 3 {
            // A new capture between pages is not in this query's order.
            frames(&w.db, &[(T0 + 999_000, w.notes, "alpha alpha alpha new")]).await;
        }
        let q = HybridQuery { limit: 7, cursor, ..query("alpha", SearchMode::Hybrid) };
        let page = w.db.reader().hybrid_search(q, query_vector(7)).await.expect("page");
        paged.extend(keys(&page));
        cursor = page.next;
        if cursor.is_none() {
            assert!(page_number >= 10, "at least 10 pages");
            break;
        }
    }
    assert_eq!(paged, keys(&whole), "the pages are the whole order");
    let unique: HashSet<_> = paged.iter().collect();
    assert_eq!(unique.len(), paged.len());
}

#[tokio::test]
async fn hostile_and_degenerate_queries_are_refused_or_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids = frames(&w.db, &[(T0, w.notes, "plain text")]).await;
    index(&w.db, &[frame_chunk(ids[0], T0, "plain text")], &[1]).await;
    let reader = w.db.reader();
    let huge = "a".repeat(50 * 1024);
    for mode in [SearchMode::Keyword, SearchMode::Semantic, SearchMode::Hybrid] {
        for bad in [
            query(&huge, mode),
            query("nul\0byte", mode),
            HybridQuery { limit: 0, ..query("x", mode) },
            HybridQuery { limit: 201, ..query("x", mode) },
            HybridQuery { alpha: f64::NAN, ..query("x", mode) },
            HybridQuery { alpha: 1.5, ..query("x", mode) },
            HybridQuery { from: Some(2), to: Some(1), ..query("x", mode) },
            HybridQuery { app: Some(String::new()), ..query("x", mode) },
        ] {
            assert!(bad.validate().is_err());
            let result = reader.hybrid_search(bad, query_vector(1)).await;
            assert!(matches!(result, Err(DbError::Invalid)), "{mode:?}");
        }
        // Blank: nothing, not an error.
        let page = reader.hybrid_search(query("   ", mode), query_vector(1)).await.expect("blank");
        assert_eq!(page.hits.len(), 0);
        // Operators only: no keyword list, the vector still searches.
        let page = reader
            .hybrid_search(query("\" OR NEAR( * ^", mode), query_vector(1))
            .await
            .expect("ops");
        let semantic = mode != SearchMode::Keyword;
        assert_eq!(page.hits.len(), usize::from(semantic), "{mode:?}");
        for injection in ["'; DROP TABLE frames; --", "text:plain", "plain*", "NEAR(plain text)"] {
            reader.hybrid_search(query(injection, mode), query_vector(1)).await.expect("literal");
        }
    }
    assert_eq!(frames(&w.db, &[(T0 + 1, w.notes, "still here")]).await.len(), 1);
}

#[test]
fn snippet_windows_and_terms() {
    let terms = terms("When is the Billing release?");
    assert!(terms.contains("billing") && terms.contains("release") && !terms.contains("the"));
    let text = ["x ".repeat(50), "billing release ".to_owned(), "y ".repeat(50)].concat();
    let snippet = semantic_snippet(&text, &terms);
    assert!(snippet.starts_with('…') && snippet.ends_with('…'));
    assert_eq!(snippet.trim_matches('…').split_whitespace().count(), 32);
    assert!(snippet.contains("billing release"));
    // No overlap: the start.
    let snippet = semantic_snippet(&"z ".repeat(40), &terms);
    assert!(snippet.starts_with("z z") && snippet.ends_with('…'));
    assert_eq!(semantic_snippet("short text", &terms), "short text");
}

#[tokio::test]
async fn hybrid_keyword_lists_continue_with_any_term_matches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let w = world(dir.path()).await;
    let ids = frames(
        &w.db,
        &[
            (T0, w.notes, "wireguard vpn config for staging"),
            (T0 + 1_000, w.notes, "the staging cluster is green"),
            (T0 + 2_000, w.notes, "lunch menu"),
        ],
    )
    .await;
    index(&w.db, &[frame_chunk(ids[2], T0 + 2_000, "lunch menu")], &[1]).await;
    let question = "how do I connect to the vpn for staging";

    // Keyword mode is the Phase 0 search: every term, so nothing here.
    let page =
        w.db.reader()
            .hybrid_search(query(question, SearchMode::Keyword), None)
            .await
            .expect("keyword");
    assert_eq!(page.hits.len(), 0);

    // Hybrid: frame 0 has two of the words, frame 1 one; both are keyword
    // hits, ranked by bm25, and the snippet comes from the any-term match.
    let page =
        w.db.reader()
            .hybrid_search(query(question, SearchMode::Hybrid), query_vector(1))
            .await
            .expect("hybrid");
    let keyword: Vec<i64> = page
        .hits
        .iter()
        .filter(|hit| hit.matched_by.contains(&MatchedBy::Keyword))
        .map(|hit| hit.id)
        .collect();
    assert_eq!(keyword, vec![ids[0], ids[1]]);
    let vpn = page.hits.iter().find(|hit| hit.id == ids[0]).expect("keyword hit");
    assert!(vpn.snippet.contains("vpn"), "{}", vpn.snippet);
    // A semantic-only hit with no keyword match still has a snippet.
    let lunch = page.hits.iter().find(|hit| hit.id == ids[2]).expect("semantic hit");
    assert_eq!(lunch.matched_by, [MatchedBy::Semantic]);
    assert_eq!(lunch.snippet, "lunch menu");
}
