use std::path::PathBuf;

use aftersight_models::VerifiedModelPath;

fn main() {
    let _forged = VerifiedModelPath::new(PathBuf::from("/tmp/evil/ggml-small.bin"));
}
