//! Writes the `OpenAPI` document to `packages/client-ts/openapi.json`, or to the
//! path given as the first argument. `just openapi` runs this.

use std::path::PathBuf;

fn main() -> std::io::Result<()> {
    let target = std::env::args_os().nth(1).map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packages/client-ts/openapi.json"),
        PathBuf::from,
    );
    std::fs::write(&target, aftersight_api::openapi_document_bytes())?;
    println!("wrote {}", target.display());
    Ok(())
}
