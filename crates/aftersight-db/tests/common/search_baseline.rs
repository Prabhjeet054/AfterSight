//! The searches whose results must not change across the Phase 2 upgrade.
//!
//! The same file was run by the v0.2.0 code against the committed fixture to
//! record `tests/fixtures/phase1-v0.2.0/search_baseline.txt`; the upgrade test
//! runs it again after migrating and compares line for line.

// `format!` is banned workspace-wide to keep SQL from being built with it.
// Here it only renders results for comparison; no statement is formatted.
#![allow(clippy::disallowed_macros)]

use aftersight_db::{
    CaptureDb, HybridPage, HybridQuery, QueryVector, SearchMode, SearchQuery, SearchSources,
};

/// Dimension of the fixture's vectors (`multilingual-e5-small`).
const DIM: usize = 384;
const MODEL: &str = "multilingual-e5-small";

fn unit(seed: usize) -> Vec<f32> {
    let mut out = vec![0.0; DIM];
    out[seed % DIM] = 1.0;
    out
}

fn render_hybrid(name: &str, page: &HybridPage) -> String {
    let mut line = [name, " mode=", &format!("{:?}", page.mode)].concat();
    line.push_str(&[" degraded=", &format!("{:?}", page.degraded), " hits="].concat());
    for hit in &page.hits {
        line.push_str(&format!(
            "[{:?}:{}:{:.6}:{:?}:{}]",
            hit.source, hit.id, hit.score, hit.matched_by, hit.snippet
        ));
    }
    line
}

async fn keyword(db: &CaptureDb, name: &str, q: &str) -> String {
    let page = db.search(SearchQuery::new(q)).await.expect("keyword search");
    let mut line = [name, " hits="].concat();
    for hit in &page.hits {
        line.push_str(&format!("[{}:{:.6}:{}]", hit.frame_id.as_raw(), hit.rank, hit.snippet));
    }
    line
}

async fn hybrid(
    db: &CaptureDb,
    name: &str,
    q: &str,
    mode: Option<SearchMode>,
    vector: Option<usize>,
) -> String {
    let mut query = HybridQuery::new(q);
    query.sources = SearchSources::ALL;
    query.mode = mode;
    let vector = vector.map(|seed| QueryVector { model: MODEL.to_owned(), vector: unit(seed) });
    let page = db.reader().hybrid_search(query, vector).await.expect("hybrid search");
    render_hybrid(name, &page)
}

/// One line per search, in a fixed order.
pub async fn run(db: &CaptureDb) -> Vec<String> {
    vec![
        keyword(db, "keyword:fixturecanary", "fixturecanary").await,
        keyword(db, "keyword:invoice", "invoice").await,
        keyword(db, "keyword:roadmap", "roadmap").await,
        hybrid(db, "transcript:fixturespoken", "fixturespoken", Some(SearchMode::Keyword), None)
            .await,
        hybrid(db, "transcript:invoice", "invoice", Some(SearchMode::Keyword), None).await,
        hybrid(db, "hybrid:invoice", "invoice", None, Some(7)).await,
        hybrid(db, "hybrid:roadmap", "roadmap", None, Some(3)).await,
        hybrid(db, "semantic:seed3", "billing", Some(SearchMode::Semantic), Some(3)).await,
    ]
}
