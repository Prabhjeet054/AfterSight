//! The preview (ADR 0047): the user sees exactly the bytes a cloud request
//! will send, and approves, cancels, or removes items and approves the rest.
//!
//! [`crate::EgressBroker::send_payload`] parks the request here and publishes
//! [`PreviewEvent::Requested`]; the daemon forwards it to the desktop app as
//! a websocket event, and the app reads [`PreviewRequest`] through an admin
//! route. Approval names the SHA-256 of the bytes the user saw (after any
//! removal), so what is approved is exactly what is sent; only then is a
//! single-use approval token minted for that hash.
//!
//! A preview not answered in [`PREVIEW_TTL`] is cancelled. At most
//! [`MAX_PENDING_PREVIEWS`] wait at once. "Stop all network activity"
//! cancels them all.

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use aftersight_scrub::outbound::{ItemId, OutboundPayload};
use tokio::sync::{broadcast, oneshot};

use crate::error::EgressError;
use crate::ledger::hex;

/// How long a preview waits for the user.
pub const PREVIEW_TTL: Duration = Duration::from_mins(10);

/// Most previews waiting at once.
pub const MAX_PENDING_PREVIEWS: usize = 16;

/// One context item, as the preview lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewItem {
    /// Number within the request; pass it to remove the item.
    pub id: u32,
    /// `screen`, `transcript`, `entity`, `user` or `assistant`.
    pub kind: &'static str,
    /// Bytes of its text as sent.
    pub bytes: usize,
    /// Redactions in it.
    pub redactions: u32,
    /// Pseudonym tokens in it.
    pub pseudonyms: usize,
    /// Its data classes.
    pub data_classes: u32,
}

/// What the desktop app shows before a cloud request leaves.
#[derive(Clone, PartialEq, Eq)]
pub struct PreviewRequest {
    /// Preview id.
    pub id: u64,
    /// [`crate::Purpose::label`].
    pub purpose: String,
    /// What the request is for, in words ("Answer a chat question").
    pub description: String,
    /// The provider, in words ("Anthropic, claude-...").
    pub provider: String,
    /// Exactly what will be sent, after scrubbing and pseudonymization.
    pub payload_text: String,
    /// Lowercase hex SHA-256 of `payload_text`'s bytes. Approval names it.
    pub payload_sha256: String,
    /// [`crate::DataClasses::bits`].
    pub data_classes: u32,
    /// The context items still in the request.
    pub items: Vec<PreviewItem>,
    /// Redactions made.
    pub redaction_count: u32,
    /// Distinct pseudonym tokens.
    pub pseudonym_count: u32,
    /// `payload_text` length in bytes.
    pub size: usize,
    /// Estimated cost, in micro-dollars.
    pub est_cost_micro_usd: u64,
    /// Unix milliseconds when it stops waiting.
    pub expires_at_ms: i64,
}

impl fmt::Debug for PreviewRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreviewRequest")
            .field("id", &self.id)
            .field("purpose", &self.purpose)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Preview lifecycle events, for the websocket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreviewEvent {
    /// A preview is waiting.
    Requested {
        /// Preview id.
        id: u64,
    },
    /// It was approved, cancelled or expired.
    Resolved {
        /// Preview id.
        id: u64,
    },
}

/// What the request's caller hears back.
pub(crate) enum Decision {
    Approve(OutboundPayload),
    Cancel,
}

/// The preview's text and counts.
pub(crate) struct PreviewMeta {
    pub(crate) purpose: String,
    pub(crate) description: String,
    pub(crate) provider: String,
    pub(crate) est_cost_micro_usd: u64,
    pub(crate) expires_at_ms: i64,
}

struct Slot {
    meta: PreviewMeta,
    payload: OutboundPayload,
    reply: oneshot::Sender<Decision>,
}

pub(crate) struct Previews {
    slots: Mutex<HashMap<u64, Slot>>,
    next: AtomicU64,
    events: broadcast::Sender<PreviewEvent>,
}

impl Default for Previews {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            events: broadcast::channel(64).0,
        }
    }
}

/// Removes the slot when the waiting request ends for any reason.
struct Waiting<'a> {
    previews: &'a Previews,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let removed =
            self.previews.slots.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.id);
        if removed.is_some() {
            let _ = self.previews.events.send(PreviewEvent::Resolved { id: self.id });
        }
    }
}

pub(crate) fn view(id: u64, meta: &PreviewMeta, payload: &OutboundPayload) -> PreviewRequest {
    PreviewRequest {
        id,
        purpose: meta.purpose.clone(),
        description: meta.description.clone(),
        provider: meta.provider.clone(),
        payload_text: payload.text().to_owned(),
        payload_sha256: hex(&payload.sha256()),
        data_classes: payload.data_classes(),
        items: payload
            .items()
            .map(|item| PreviewItem {
                id: item.id.0,
                kind: item.kind.label(),
                bytes: item.text.len(),
                redactions: item.redaction_count(),
                pseudonyms: item.pseudonym_count(),
                data_classes: item.data_classes(),
            })
            .collect(),
        redaction_count: payload.redaction_count(),
        pseudonym_count: payload.pseudonym_count(),
        size: payload.len(),
        est_cost_micro_usd: meta.est_cost_micro_usd,
        expires_at_ms: meta.expires_at_ms,
    }
}

fn ids(removed: &[u32]) -> Vec<ItemId> {
    removed.iter().copied().map(ItemId).collect()
}

impl Previews {
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<PreviewEvent> {
        self.events.subscribe()
    }

    /// Parks `payload` and waits for the user, at most `ttl`.
    pub(crate) async fn ask(
        &self,
        meta: PreviewMeta,
        payload: OutboundPayload,
        ttl: Duration,
    ) -> Result<Decision, EgressError> {
        let (reply, answer) = oneshot::channel();
        let id = {
            let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
            if slots.len() >= MAX_PENDING_PREVIEWS {
                return Err(EgressError::Preview);
            }
            let id = self.next.fetch_add(1, Ordering::Relaxed);
            slots.insert(id, Slot { meta, payload, reply });
            id
        };
        let _waiting = Waiting { previews: self, id };
        let _ = self.events.send(PreviewEvent::Requested { id });
        match tokio::time::timeout(ttl, answer).await {
            Ok(Ok(decision)) => Ok(decision),
            Ok(Err(_)) | Err(_) => Ok(Decision::Cancel),
        }
    }

    pub(crate) fn get(&self, id: u64) -> Option<PreviewRequest> {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.get(&id).map(|slot| view(id, &slot.meta, &slot.payload))
    }

    pub(crate) fn pending(&self) -> Vec<u64> {
        let mut ids: Vec<u64> =
            self.slots.lock().unwrap_or_else(PoisonError::into_inner).keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// The preview as it would be with `removed` taken out, so the user sees
    /// the exact bytes before approving.
    pub(crate) fn without(&self, id: u64, removed: &[u32]) -> Result<PreviewRequest, EgressError> {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = slots.get(&id).ok_or(EgressError::Preview)?;
        let payload = slot.payload.without(&ids(removed)).map_err(|_| EgressError::Preview)?;
        Ok(view(id, &slot.meta, &payload))
    }

    /// Approves the request without `removed`, if `payload_sha256` is the
    /// hash of exactly those bytes.
    pub(crate) fn approve(
        &self,
        id: u64,
        removed: &[u32],
        payload_sha256: &str,
    ) -> Result<(), EgressError> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = slots.get(&id).ok_or(EgressError::Preview)?;
        let payload = if removed.is_empty() {
            slot.payload.clone()
        } else {
            slot.payload.without(&ids(removed)).map_err(|_| EgressError::Preview)?
        };
        if !hex(&payload.sha256()).eq_ignore_ascii_case(payload_sha256.trim()) {
            return Err(EgressError::Approval);
        }
        let slot = slots.remove(&id).ok_or(EgressError::Preview)?;
        drop(slots);
        let _ = slot.reply.send(Decision::Approve(payload));
        let _ = self.events.send(PreviewEvent::Resolved { id });
        Ok(())
    }

    pub(crate) fn cancel(&self, id: u64) -> Result<(), EgressError> {
        let slot = self
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id)
            .ok_or(EgressError::Preview)?;
        let _ = slot.reply.send(Decision::Cancel);
        let _ = self.events.send(PreviewEvent::Resolved { id });
        Ok(())
    }

    pub(crate) fn cancel_all(&self) {
        let drained: Vec<(u64, Slot)> =
            self.slots.lock().unwrap_or_else(PoisonError::into_inner).drain().collect();
        for (id, slot) in drained {
            let _ = slot.reply.send(Decision::Cancel);
            let _ = self.events.send(PreviewEvent::Resolved { id });
        }
    }
}
