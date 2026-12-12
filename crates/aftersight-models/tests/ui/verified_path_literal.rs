use std::path::PathBuf;

use aftersight_models::{ModelId, ModelKind, VerifiedModelPath};

fn main() {
    let _forged = VerifiedModelPath {
        id: ModelId::parse("whisper-small").unwrap(),
        kind: ModelKind::Stt,
        dir: PathBuf::from("/tmp/evil"),
        files: vec![("ggml-small.bin".to_owned(), PathBuf::from("/tmp/evil/ggml-small.bin"))],
    };
}
