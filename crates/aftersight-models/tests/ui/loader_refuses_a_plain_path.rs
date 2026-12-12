use std::path::Path;

use aftersight_models::VerifiedModelPath;

// The shape of every model loader: it takes a VerifiedModelPath only.
fn load_stt(_model: VerifiedModelPath) {}

fn main() {
    load_stt(Path::new("/tmp/evil/ggml-small.bin"));
}
