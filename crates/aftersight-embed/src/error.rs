//! Errors. None carries input text or a vector.

/// Why an embedding call failed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum EmbedError {
    /// The model is not an embedding model this crate knows, or a file is
    /// missing or not as expected.
    #[error("the embedding model cannot be used: {0}")]
    Model(&'static str),
    /// ONNX Runtime or the tokenizer failed.
    #[error("embedding failed: {0}")]
    Engine(&'static str),
    /// Text `index` of the call still contains a high-severity secret. Nothing
    /// in the call was embedded.
    #[error("text {index} still contains an unredacted {label}; nothing was embedded")]
    Unscrubbed {
        /// Position of the text in the call.
        index: usize,
        /// The scrubber label that matched, such as `PRIVATEKEY`.
        label: &'static str,
    },
    /// The governor did not grant an embedding permit in time.
    #[error("the governor did not allow embedding in time")]
    Busy,
    /// The vector store failed.
    #[error("vector store: {0}")]
    Store(&'static str),
    /// Stopped before finishing.
    #[error("stopped")]
    Stopped,
}
