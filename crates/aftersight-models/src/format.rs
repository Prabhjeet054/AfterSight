//! File formats a model may use. Executable formats such as pickle never pass.

use crate::error::ModelError;
use crate::manifest::ModelKind;

/// How a file is read, from its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    /// ONNX protobuf.
    Onnx,
    /// whisper.cpp ggml weights (`.bin`, magic `lmgg`).
    Ggml,
    /// GGUF weights.
    Gguf,
    /// Tokenizer or label JSON.
    Json,
    /// Plain-text tokens or vocabulary.
    Text,
    /// `SentencePiece` model (protobuf).
    SentencePiece,
    /// Tesseract language data (`.traineddata`): a table of component
    /// offsets, then the components. Data only; Tesseract parses it.
    Traineddata,
}

/// The most components a `traineddata` file has (Tesseract 5 defines 24).
const TRAINEDDATA_MAX_ENTRIES: i32 = 64;

/// Extensions that can execute code when loaded. Always refused.
const EXECUTABLE_EXTENSIONS: &[&str] =
    &[".pt", ".pth", ".pkl", ".pickle", ".ckpt", ".joblib", ".npy", ".npz", ".h5"];

impl FileFormat {
    /// The format of `name` for a model of `kind`, or why it is refused.
    ///
    /// `.bin` is accepted only for speech-to-text, where it is whisper.cpp's
    /// ggml format; elsewhere `.bin` is usually a pickled torch checkpoint.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn for_name(name: &str, kind: ModelKind) -> Result<Self, ModelError> {
        let lower = name.to_ascii_lowercase();
        if EXECUTABLE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
            return Err(ModelError::Manifest(
                "executable model formats such as pickle are refused",
            ));
        }
        let format = match lower.rsplit_once('.').map(|(_, ext)| ext) {
            Some("onnx") => Self::Onnx,
            Some("bin") if kind == ModelKind::Stt => Self::Ggml,
            Some("gguf") => Self::Gguf,
            Some("json") => Self::Json,
            Some("txt") => Self::Text,
            Some("model") => Self::SentencePiece,
            Some("traineddata") if kind == ModelKind::Ocr => Self::Traineddata,
            _ => return Err(ModelError::Manifest("model file extension is not allowed")),
        };
        Ok(format)
    }

    /// True when a model's main weights may use this format.
    pub(crate) fn is_weights(self) -> bool {
        matches!(self, Self::Onnx | Self::Ggml | Self::Gguf | Self::Traineddata)
    }

    /// Checks the first bytes of a file against the format.
    ///
    /// A zip (`PK\x03\x04`, the torch checkpoint container) or a pickle stream
    /// (`0x80` protocol byte) is refused for every format.
    ///
    /// # Errors
    ///
    /// A [`ModelError`] for each refusal named above.
    pub fn check_magic(self, head: &[u8]) -> Result<(), ModelError> {
        if head.starts_with(b"PK\x03\x04") || head.first() == Some(&0x80) {
            return Err(ModelError::Integrity("model file is an archive or a pickle"));
        }
        let ok = match self {
            Self::Ggml => head.starts_with(b"lmgg"),
            Self::Gguf => head.starts_with(b"GGUF"),
            // ONNX ModelProto starts with field 1 (ir_version), varint: 0x08.
            Self::Onnx => head.first() == Some(&0x08),
            // SentencePiece ModelProto starts with field 1 (pieces), length-delimited: 0x0a.
            Self::SentencePiece => head.first() == Some(&0x0a),
            // Little-endian i32 component count, then i64 offsets: the first
            // is absent (-1) or points past the offset table.
            Self::Traineddata => traineddata_header(head),
            Self::Json => head
                .iter()
                .find(|b| !b.is_ascii_whitespace())
                .is_some_and(|b| matches!(b, b'{' | b'[')),
            // UTF-8 text: no NUL or control bytes other than tab, LF, CR.
            Self::Text => {
                !head.is_empty()
                    && head
                        .iter()
                        .all(|&b| b >= 0x20 && b != 0x7f || matches!(b, b'\t' | b'\n' | b'\r'))
            }
        };
        if ok {
            Ok(())
        } else {
            Err(ModelError::Integrity("model file is not in the expected format"))
        }
    }
}

/// The `traineddata` header check (needs the first 12 bytes).
fn traineddata_header(head: &[u8]) -> bool {
    let (Some(count), Some(first)) = (head.get(0..4), head.get(4..12)) else { return false };
    let count = i32::from_le_bytes([count[0], count[1], count[2], count[3]]);
    let first = i64::from_le_bytes([
        first[0], first[1], first[2], first[3], first[4], first[5], first[6], first[7],
    ]);
    (1..=TRAINEDDATA_MAX_ENTRIES).contains(&count)
        && (first == -1 || first >= 4 + 8 * i64::from(count))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traineddata_is_ocr_only_and_checked_by_its_header() {
        assert_eq!(
            FileFormat::for_name("eng.traineddata", ModelKind::Ocr).unwrap(),
            FileFormat::Traineddata
        );
        assert!(FileFormat::for_name("eng.traineddata", ModelKind::TextEmbed).is_err());
        // tessdata_fast eng: 24 components, the first absent.
        let mut real = vec![0x18, 0, 0, 0];
        real.extend_from_slice(&[0xff; 12]);
        assert!(FileFormat::Traineddata.check_magic(&real).is_ok());
        let mut pointed = vec![0x18, 0, 0, 0];
        pointed.extend_from_slice(&(4_i64 + 8 * 24).to_le_bytes());
        assert!(FileFormat::Traineddata.check_magic(&pointed).is_ok());
        let mut inside = vec![0x18, 0, 0, 0];
        inside.extend_from_slice(&8_i64.to_le_bytes());
        assert!(FileFormat::Traineddata.check_magic(&inside).is_err(), "offset inside the table");
        assert!(FileFormat::Traineddata
            .check_magic(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff])
            .is_err());
        assert!(FileFormat::Traineddata.check_magic(b"PK\x03\x04").is_err());
        assert!(FileFormat::Traineddata.check_magic(&[0x18, 0, 0]).is_err(), "short");
    }

    #[test]
    fn pickle_is_refused_by_name_and_by_content() {
        for name in ["model.pt", "model.pth", "weights.ckpt", "x.pkl", "MODEL.PT"] {
            assert!(FileFormat::for_name(name, ModelKind::Stt).is_err(), "{name}");
        }
        assert!(FileFormat::for_name("pytorch_model.bin", ModelKind::TextEmbed).is_err());
        assert_eq!(
            FileFormat::for_name("ggml-small.bin", ModelKind::Stt).unwrap(),
            FileFormat::Ggml
        );
        assert!(FileFormat::for_name("model.safetensors.exe", ModelKind::Vad).is_err());

        assert!(FileFormat::Ggml.check_magic(b"lmgg\x9a\xca").is_ok());
        assert!(FileFormat::Ggml.check_magic(b"PK\x03\x04").is_err());
        assert!(FileFormat::Onnx.check_magic(b"\x08\x08\x12").is_ok());
        assert!(FileFormat::Onnx.check_magic(b"\x80\x02}q").is_err());
        assert!(FileFormat::Onnx.check_magic(b"PK\x03\x04\x08").is_err());
        assert!(FileFormat::Json.check_magic(b"  {\"a\":1}").is_ok());
        assert!(FileFormat::Json.check_magic(b"\x80\x02").is_err());
    }
}
