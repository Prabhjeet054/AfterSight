use std::path::PathBuf;

use aftersight_models::VerifiedModelPath;

fn main() {
    let _forged: VerifiedModelPath = PathBuf::from("/tmp/evil/ggml-small.bin").into();
}
