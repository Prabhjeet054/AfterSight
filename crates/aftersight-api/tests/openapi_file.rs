//! `packages/client-ts/openapi.json` must match the document the handlers build.
//!
//! CI runs this, so a route or schema change without `just openapi` fails.

use std::path::PathBuf;

#[test]
fn the_committed_openapi_json_is_current() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/client-ts/openapi.json");
    let committed = std::fs::read(&path).unwrap_or_default();
    assert!(
        committed == aftersight_api::openapi_document_bytes(),
        "{} is out of date. Run `just openapi` and commit the result.",
        path.display()
    );
}
