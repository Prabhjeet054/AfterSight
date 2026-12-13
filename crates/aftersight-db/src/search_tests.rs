use std::sync::Arc;
use std::time::Duration;

use aftersight_core::{Metrics, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};

use crate::rows::{FrameWrite, TextSource};
use crate::search::time_range_plan;
use crate::{
    CaptureDb, DbError, NopMediaCleanup, SearchCursor, SearchQuery, WriterSecrets, SEARCH_TIMEOUT,
};

fn open_db(dir: &std::path::Path) -> CaptureDb {
    let master = MasterKey::generate().expect("os rng");
    let key = derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class");
    let secrets = WriterSecrets {
        media_root: derive_key(&master, KeyClass::MediaRoot, b"").expect("phase 0 key class"),
        audio_root: derive_key(&master, KeyClass::AudioRoot, b"").expect("phase 1 key class"),
        audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
    };
    CaptureDb::open(
        dir,
        &key,
        secrets,
        Arc::new(NopMediaCleanup),
        "0.1.0-test",
        &TestClock::new(1),
        Arc::new(Metrics::new()),
        1,
    )
    .expect("open")
}

async fn insert(db: &CaptureDb, bundle: &str, name: &str, ts: i64, text: &str, title: &str) {
    let app = db.writer().upsert_app(bundle, name).await.expect("app");
    let segment = db.writer().insert_segment(ts, None, Some("seg")).await.expect("segment");
    let frame = FrameWrite {
        id: None,
        ts,
        segment_id: segment,
        monitor_id: 1,
        app_id: app,
        window_title: Some(title.to_owned()),
        url: None,
        media_path: None,
        phash: None,
        text_source: TextSource::Ax,
        redaction_count: 0,
        text: text.to_owned(),
    };
    db.writer().try_insert_frame(frame).expect("queue").await.expect("reply").expect("insert");
}

#[tokio::test]
async fn search_filters_rank_and_timeline_pages() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    insert(&db, "com.example.notes", "Notes", 10, "alpha beta gamma", "inbox").await;
    insert(&db, "com.example.notes", "Notes", 20, "alpha other", "inbox").await;
    insert(&db, "com.example.mail", "Mail", 30, "alpha beta gamma", "compose").await;

    let both = db.reader().search(SearchQuery::new("alpha gamma")).await.expect("and");
    let mut both_ts: Vec<_> = both.hits.iter().map(|hit| hit.ts).collect();
    both_ts.sort_unstable();
    assert_eq!(both_ts, vec![10, 30]);

    let phrase = db.reader().search(SearchQuery::new("\"alpha beta\"")).await.expect("phrase");
    let mut phrase_ts: Vec<_> = phrase.hits.iter().map(|hit| hit.ts).collect();
    phrase_ts.sort_unstable();
    assert_eq!(phrase_ts, vec![10, 30]);
    assert!(phrase.hits.iter().all(|hit| hit.snippet.contains('…') || !hit.snippet.is_empty()));

    let excluded = db.reader().search(SearchQuery::new("alpha -other")).await.expect("exclude");
    assert!(excluded.hits.iter().all(|hit| hit.ts != 20));
    assert!(excluded.hits.iter().any(|hit| hit.ts == 10));

    let prefix = db.reader().search(SearchQuery::new("alp*")).await.expect("prefix");
    assert_eq!(prefix.hits.len(), 3);

    let mut by_app = SearchQuery::new("alpha");
    by_app.app = Some("com.example.mail".to_owned());
    let mailed = db.reader().search(by_app).await.expect("app");
    assert_eq!(mailed.hits.len(), 1);
    assert_eq!(mailed.hits[0].ts, 30);
    assert_eq!(mailed.hits[0].app, "Mail");

    let mut ranged = SearchQuery::new("alpha");
    ranged.from = Some(15);
    ranged.to = Some(25);
    let window = db.reader().search(ranged).await.expect("range");
    assert_eq!(window.hits.len(), 1);
    assert_eq!(window.hits[0].ts, 20);

    let mut timeline = SearchQuery::new("");
    timeline.limit = 2;
    let first = db.reader().search(timeline).await.expect("timeline");
    assert_eq!(first.hits.len(), 2);
    assert_eq!(first.hits[0].ts, 30);
    assert_eq!(first.hits[1].ts, 20);
    let cursor = first.next.expect("next page");
    assert!(matches!(cursor, SearchCursor::Time { ts: 20, .. }));
    let mut second_query = SearchQuery::new("   ");
    second_query.limit = 2;
    second_query.cursor = Some(cursor);
    let second = db.reader().search(second_query).await.expect("page 2");
    assert_eq!(second.hits.len(), 1);
    assert_eq!(second.hits[0].ts, 10);
    assert!(second.next.is_none());

    let mut cursor = None;
    let mut seen = Vec::new();
    for _ in 0..4 {
        let mut page_query = SearchQuery::new("alpha");
        page_query.limit = 1;
        page_query.cursor = cursor;
        let page = db.reader().search(page_query).await.expect("rank page");
        assert!(page.hits.len() <= 1);
        for hit in &page.hits {
            assert!(!seen.contains(&hit.frame_id));
            seen.push(hit.frame_id);
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(seen.len(), 3);

    db.writer().rebuild_search().await.expect("rebuild");
    let again = db.reader().search(SearchQuery::new("gamma")).await.expect("after rebuild");
    assert_eq!(again.hits.len(), 2);

    let hostile = db.reader().search(SearchQuery::new("NEAR(a b)")).await.expect("hostile");
    assert!(hostile.hits.is_empty());
    assert_eq!(
        db.reader().search(SearchQuery::new("a\0b")).await.expect_err("nul"),
        DbError::Invalid
    );
}

#[tokio::test]
async fn time_range_plans_use_the_frame_indexes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    let plan = db.reader().read(|conn| time_range_plan(conn, false)).await.expect("plan");
    assert!(plan.contains("idx_frames_ts"), "{plan}");
    let app_plan = db.reader().read(|conn| time_range_plan(conn, true)).await.expect("app plan");
    assert!(app_plan.contains("idx_frames_app_ts"), "{app_plan}");
}

#[tokio::test]
async fn search_timeout_interrupts_and_returns_the_connection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = open_db(dir.path());
    assert_eq!(SEARCH_TIMEOUT, Duration::from_secs(2));
    let err = db
        .reader()
        .read_timeout(Duration::from_millis(50), |conn| {
            conn.query_row(
                "WITH RECURSIVE c(x) AS (
                    SELECT 1
                    UNION ALL
                    SELECT x + 1 FROM c WHERE x < 100000000
                 )
                 SELECT max(x) FROM c",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|_| ())
            .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect_err("timeout");
    assert_eq!(err, DbError::Timeout);
    let value = db
        .reader()
        .read_timeout(Duration::from_secs(1), |conn| {
            conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))
                .map_err(|err| crate::error::statement_error(&err).into_db())
        })
        .await
        .expect("reused");
    assert_eq!(value, 1);
}
