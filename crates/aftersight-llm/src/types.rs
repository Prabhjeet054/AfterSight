//! Requests, answer tokens and model descriptions.
//!
//! [`Debug`] on anything that holds prompt or answer text prints lengths,
//! never the text: these types can end up in a log line by accident.

use std::fmt;

use crate::error::LlmError;

/// Most messages in one request.
pub const MAX_MESSAGES: usize = 256;
/// Most bytes of system prompt and messages together.
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Largest `max_tokens`.
pub const MAX_OUTPUT_TOKENS: u32 = 32_768;
/// Most stop sequences, and the longest one in bytes.
pub const MAX_STOPS: usize = 8;
/// Longest stop sequence in bytes.
pub const MAX_STOP_BYTES: usize = 64;

/// Who wrote a message. There is no tool role: the model cannot act.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The person asking.
    User,
    /// An earlier answer.
    Assistant,
}

impl Role {
    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One turn of the conversation.
#[derive(Clone, PartialEq, Eq)]
pub struct Message {
    /// Who wrote it.
    pub role: Role,
    /// The text.
    pub content: String,
}

impl Message {
    /// A user turn.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self { role: Role::User, content: content.into() }
    }

    /// An assistant turn.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: content.into() }
    }
}

impl fmt::Debug for Message {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Message")
            .field("role", &self.role)
            .field("content_bytes", &self.content.len())
            .finish()
    }
}

/// One answer to generate.
#[derive(Clone, PartialEq)]
pub struct GenerateRequest {
    /// The system prompt, sent first.
    pub system: Option<String>,
    /// The conversation, oldest first; the last one is the question.
    pub messages: Vec<Message>,
    /// Most tokens to generate (1 through [`MAX_OUTPUT_TOKENS`]).
    pub max_tokens: u32,
    /// Sampling temperature, 0 through 2.
    pub temperature: f32,
    /// Stop sequences (at most [`MAX_STOPS`], each 1 through
    /// [`MAX_STOP_BYTES`] bytes).
    pub stop: Vec<String>,
    /// The context window to run with, in tokens (512 through
    /// [`MAX_CONTEXT_TOKENS`]). `None` leaves the runtime's default, which
    /// for Ollama 0.40 depends on memory (4,096 on a 16 GB Mac) and cuts a
    /// longer prompt from the front, system prompt first.
    pub context_tokens: Option<u32>,
}

/// The largest context window a request may ask for.
pub const MAX_CONTEXT_TOKENS: u32 = 131_072;

impl GenerateRequest {
    /// Checks the documented bounds.
    ///
    /// # Errors
    ///
    /// [`LlmError::Invalid`] naming the first bound broken.
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.messages.is_empty() || self.messages.len() > MAX_MESSAGES {
            return Err(LlmError::Invalid("1 to 256 messages"));
        }
        let bytes = self.system.as_ref().map_or(0, String::len)
            + self.messages.iter().map(|message| message.content.len()).sum::<usize>();
        if bytes > MAX_REQUEST_BYTES {
            return Err(LlmError::Invalid("the request is larger than 4 MiB"));
        }
        if self.max_tokens == 0 || self.max_tokens > MAX_OUTPUT_TOKENS {
            return Err(LlmError::Invalid("max_tokens must be from 1 to 32768"));
        }
        if !(0.0..=2.0).contains(&self.temperature) {
            return Err(LlmError::Invalid("temperature must be from 0 to 2"));
        }
        if self.stop.len() > MAX_STOPS
            || self.stop.iter().any(|stop| stop.is_empty() || stop.len() > MAX_STOP_BYTES)
        {
            return Err(LlmError::Invalid("at most 8 stop sequences of 1 to 64 bytes"));
        }
        if self.context_tokens.is_some_and(|tokens| !(512..=MAX_CONTEXT_TOKENS).contains(&tokens)) {
            return Err(LlmError::Invalid("context_tokens must be from 512 to 131072"));
        }
        Ok(())
    }
}

impl fmt::Debug for GenerateRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GenerateRequest")
            .field("system_bytes", &self.system.as_ref().map(String::len))
            .field("messages", &self.messages)
            .field("max_tokens", &self.max_tokens)
            .field("temperature", &self.temperature)
            .field("stops", &self.stop.len())
            .field("context_tokens", &self.context_tokens)
            .finish()
    }
}

/// One item of an answer stream.
#[derive(Clone, PartialEq, Eq)]
pub enum Token {
    /// The next piece of answer text.
    Text(String),
    /// The answer is complete. Nothing follows.
    Done(Finish),
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => formatter.debug_tuple("Text").field(&text.len()).finish(),
            Self::Done(finish) => formatter.debug_tuple("Done").field(finish).finish(),
        }
    }
}

/// How an answer ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Finish {
    /// Why it stopped.
    pub reason: FinishReason,
    /// Tokens generated, when the runtime reports it.
    pub output_tokens: Option<u64>,
}

/// Why an answer stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishReason {
    /// The model finished, or hit a stop sequence.
    Stop,
    /// `max_tokens` was reached.
    Length,
    /// Any other reason the runtime gave.
    Other,
}

/// An installed model, as listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSummary {
    /// Name to select it by, such as `llama3.2:latest`.
    pub name: String,
    /// SHA-256 digest, 64 lowercase hex characters.
    pub digest: String,
    /// Size on disk in bytes.
    pub size: u64,
    /// Model family, such as `llama`.
    pub family: Option<String>,
    /// Parameter count as the runtime writes it, such as `3.2B`.
    pub parameter_size: Option<String>,
    /// Quantization, such as `Q4_K_M`.
    pub quantization: Option<String>,
}

/// Details of one installed model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// Name it was looked up by, as installed.
    pub name: String,
    /// SHA-256 digest, 64 lowercase hex characters.
    pub digest: String,
    /// Context window in tokens, when the runtime reports it.
    pub context_len: Option<u64>,
    /// Model family, such as `llama`.
    pub family: Option<String>,
    /// Size on disk in bytes.
    pub size: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> GenerateRequest {
        GenerateRequest {
            system: Some("system secret".to_owned()),
            messages: vec![Message::user("question secret")],
            max_tokens: 64,
            temperature: 0.2,
            stop: vec![],
            context_tokens: None,
        }
    }

    #[test]
    fn debug_prints_lengths_not_text() {
        let shown = format!("{:?} {:?}", request(), Token::Text("answer secret".to_owned()));
        assert!(!shown.contains("secret"), "{shown}");
        assert!(shown.contains("content_bytes: 15"), "{shown}");
    }

    #[test]
    fn bounds_are_checked() {
        assert_eq!(request().validate(), Ok(()));
        let mut bad = request();
        bad.messages.clear();
        assert!(bad.validate().is_err());
        let mut bad = request();
        bad.max_tokens = 0;
        assert!(bad.validate().is_err());
        let mut bad = request();
        bad.temperature = f32::NAN;
        assert!(bad.validate().is_err());
        let mut bad = request();
        bad.stop = vec![String::new()];
        assert!(bad.validate().is_err());
        let mut bad = request();
        bad.messages = vec![Message::user("x".repeat(MAX_REQUEST_BYTES + 1))];
        assert!(bad.validate().is_err());
        for (tokens, ok) in
            [(511, false), (512, true), (MAX_CONTEXT_TOKENS, true), (MAX_CONTEXT_TOKENS + 1, false)]
        {
            let mut window = request();
            window.context_tokens = Some(tokens);
            assert_eq!(window.validate().is_ok(), ok, "{tokens}");
        }
    }
}
