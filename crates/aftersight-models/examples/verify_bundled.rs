//! Checks the manifest compiled into this build.
//!
//! CI runs this instead of `aftersight models verify` because the CLI is not
//! allowed to link this crate (it talks to the daemon only). The daemon runs
//! the same `Manifest::bundled` check before any model can load, including in
//! a release build. Exit 0 when the signature verifies, or when the maintainer
//! key is still the placeholder (a release build then refuses every install).
//! Exit 1 when a real key is set and the signature does not verify.

use aftersight_models::{Manifest, ModelError};

fn main() {
    match Manifest::bundled() {
        Ok(manifest) => {
            println!("{} model(s) match the signed manifest.", manifest.entries().len());
        }
        Err(ModelError::Signature) if placeholder() => {
            println!(
                "manifest key is not set; a release build refuses every model install until it is signed"
            );
        }
        Err(err) => {
            eprintln!("manifest verification failed: {err}");
            std::process::exit(1);
        }
    }
}

fn placeholder() -> bool {
    include_str!("../../../models/manifest.pub").contains("NOT_SET")
}
