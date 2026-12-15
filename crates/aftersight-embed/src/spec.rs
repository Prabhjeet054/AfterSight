//! What each supported model's card asks for: prefixes, pooling, size.

/// How token vectors become one text vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pooling {
    /// Mean of the token vectors under the attention mask.
    Mean,
    /// The first token's vector (`[CLS]`).
    Cls,
}

/// One embedding model's requirements, from its model card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelSpec {
    /// Manifest id.
    pub id: &'static str,
    /// Prepended to queries.
    pub query_prefix: &'static str,
    /// Prepended to passages.
    pub passage_prefix: &'static str,
    /// Pooling.
    pub pooling: Pooling,
    /// L2-normalize the pooled vector.
    pub normalize: bool,
    /// Output dimension.
    pub dim: usize,
    /// Most tokens per text, special tokens and prefix included.
    pub max_tokens: usize,
}

/// Models the embedder can run. A manifest `text_embed` model not listed
/// here is refused: its prefixes and pooling would be guesses.
pub const MODEL_SPECS: &[ModelSpec] = &[
    // https://huggingface.co/intfloat/multilingual-e5-small: "query: " and
    // "passage: " prefixes, average pooling over the attention mask, then
    // normalize; XLM-RoBERTa positions allow 512 tokens.
    ModelSpec {
        id: "multilingual-e5-small",
        query_prefix: "query: ",
        passage_prefix: "passage: ",
        pooling: Pooling::Mean,
        normalize: true,
        dim: 384,
        max_tokens: 512,
    },
];

/// The spec for manifest id `id`.
#[must_use]
pub fn spec(id: &str) -> Option<&'static ModelSpec> {
    MODEL_SPECS.iter().find(|spec| spec.id == id)
}

/// The model `search.embed_model = "default"` means.
#[must_use]
pub fn default_model_id() -> &'static str {
    // Cannot fail: MODEL_SPECS is a non-empty constant.
    MODEL_SPECS[0].id
}
