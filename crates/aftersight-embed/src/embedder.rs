//! The embedding interface.

/// What a text is: the model may embed the two differently (e5 prefixes
/// `query: ` and `passage: `).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmbedKind {
    /// A search query.
    Query,
    /// Stored text: a frame's or a transcript's chunk.
    Passage,
}

/// Turns texts into unit vectors of [`Embedder::dim`] floats.
pub trait Embedder: Send + Sync {
    /// One vector per text, in order.
    ///
    /// # Errors
    ///
    /// [`crate::EmbedError`]; a refused text fails the whole call.
    fn embed(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, crate::EmbedError>;

    /// Vector length.
    fn dim(&self) -> usize;

    /// The manifest id of the model. Stored with every vector.
    fn model_id(&self) -> &str;
}

/// One batch of raw inference, with no governor and no guard: reached only
/// through [`crate::GovernedEmbedder`], which holds the permit.
pub trait InferenceEngine: Send + Sync {
    /// Vectors for one batch, at most the configured batch size. The engine
    /// adds the model's prefix for `kind`, cuts by tokens, pools, and
    /// normalizes as the model card says.
    ///
    /// # Errors
    ///
    /// [`crate::EmbedError::Engine`].
    fn infer(&self, texts: &[&str], kind: EmbedKind) -> Result<Vec<Vec<f32>>, crate::EmbedError>;

    /// Vector length.
    fn dim(&self) -> usize;

    /// The manifest id of the model.
    fn model_id(&self) -> &str;

    /// CPU cores one batch uses: the cost of its governor permit.
    fn cores(&self) -> u32 {
        1
    }

    /// Whether the model's files are still installed. Sessions loaded
    /// before an uninstall keep working from memory, so callers check this
    /// to stop using a model the user removed.
    fn installed(&self) -> bool {
        true
    }

    /// Tokens the model would see for `text` as `kind`, prefix and special
    /// tokens included, after the cut to the model's maximum. The default
    /// counts whitespace-separated words, for engines without a tokenizer.
    ///
    /// # Errors
    ///
    /// [`crate::EmbedError::Engine`] when the text cannot be tokenized.
    fn token_count(&self, text: &str, kind: EmbedKind) -> Result<usize, crate::EmbedError> {
        let _ = kind;
        Ok(text.split_whitespace().count())
    }

    /// Byte ranges in `text` of its tokens, in order, with no prefix or
    /// special tokens and no cut to the model's maximum (the chunker splits
    /// long text into windows with them). The default gives
    /// whitespace-separated words, matching the default `token_count`.
    ///
    /// # Errors
    ///
    /// [`crate::EmbedError::Engine`] when the text cannot be tokenized.
    fn token_spans(&self, text: &str) -> Result<Vec<std::ops::Range<usize>>, crate::EmbedError> {
        Ok(word_spans(text))
    }
}

/// Byte ranges of the whitespace-separated words in `text`.
#[must_use]
pub fn word_spans(text: &str) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        match (ch.is_whitespace(), start) {
            (true, Some(begin)) => {
                spans.push(begin..index);
                start = None;
            }
            (false, None) => start = Some(index),
            _ => {}
        }
    }
    if let Some(begin) = start {
        spans.push(begin..text.len());
    }
    spans
}

/// The vector for search query `query`.
///
/// # Errors
///
/// As [`Embedder::embed`].
pub fn embed_query(embedder: &dyn Embedder, query: &str) -> Result<Vec<f32>, crate::EmbedError> {
    embedder
        .embed(&[query], EmbedKind::Query)?
        .pop()
        .ok_or(crate::EmbedError::Engine("no vector for the query"))
}

/// Cosine similarity; the dot product for unit vectors. 0 for vectors of
/// different lengths or a zero vector.
#[must_use]
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
    let denominator = norm(a) * norm(b);
    if denominator == 0.0 {
        0.0
    } else {
        dot / denominator
    }
}
