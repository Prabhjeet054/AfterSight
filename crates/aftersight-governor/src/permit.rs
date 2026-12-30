//! Admission: classes, costs, revocable permits, and the waiting room.

use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use aftersight_core::SttMode;
use tokio::sync::Notify;

use crate::inputs::lock;
use crate::policy::Decision;

/// Kinds of ML work, highest priority first.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WorkClass {
    /// A chat request the user is waiting on (the LLM runs in its own
    /// process: no CPU pool here, at most one at a time).
    Llm,
    /// Speech-to-text of a live chunk.
    Stt,
    /// Diarization of a transcribed chunk.
    Diarize,
    /// Speech-to-text of a chunk left pending.
    Backfill,
    /// Embedding of new text.
    Embed,
    /// One lens invocation (Phase 2, ADR 0050). Lowest priority: it runs only
    /// when embeddings may, and waits while the user is chatting.
    Lens,
}

impl WorkClass {
    /// Every class, highest priority first.
    pub const ALL: [Self; 6] =
        [Self::Llm, Self::Stt, Self::Diarize, Self::Backfill, Self::Embed, Self::Lens];

    pub(crate) const fn rank(self) -> usize {
        match self {
            Self::Llm => 0,
            Self::Stt => 1,
            Self::Diarize => 2,
            Self::Backfill => 3,
            Self::Embed => 4,
            Self::Lens => 5,
        }
    }

    /// Stable name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Stt => "stt",
            Self::Diarize => "diarize",
            Self::Backfill => "backfill",
            Self::Embed => "embed",
            Self::Lens => "lens",
        }
    }

    const fn uses_cores(self) -> bool {
        !matches!(self, Self::Llm)
    }
}

/// Estimated cost of a piece of work, in cores.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cost(u32);

impl Cost {
    /// One core.
    pub const ONE: Self = Self(1);

    /// `cores` cores (at least one). A cost above `max_ml_cores` is clamped
    /// to it, so the work can still run alone.
    #[must_use]
    pub const fn cores(cores: u32) -> Self {
        Self(if cores == 0 { 1 } else { cores })
    }

    /// The cores asked for.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

pub(crate) struct Slots {
    pub(crate) decision: Decision,
    pub(crate) meeting: bool,
    pub(crate) max: u32,
    pub(crate) used: u32,
    pub(crate) llm_used: u32,
    pub(crate) waiting: [u32; WorkClass::ALL.len()],
}

impl Slots {
    pub(crate) fn allowed(&self, class: WorkClass) -> bool {
        match class {
            WorkClass::Llm => true,
            WorkClass::Stt => match self.decision.stt {
                SttMode::Full => true,
                SttMode::MeetingsOnly => self.meeting,
                SttMode::Paused => false,
            },
            WorkClass::Diarize => self.decision.diarize,
            // Background work waits while the user is chatting: running
            // permits see `should_yield`, new ones are granted when the chat
            // permit drops. Live speech-to-text and diarization keep going.
            WorkClass::Backfill => self.decision.backfill && self.llm_used == 0,
            // Lenses are background work like embeddings: paused on low
            // battery, in Low Power Mode, under thermal pressure or shedding.
            WorkClass::Embed | WorkClass::Lens => self.decision.embed && self.llm_used == 0,
        }
    }

    fn cores_for(&self, class: WorkClass, cost: Cost) -> u32 {
        if class.uses_cores() {
            cost.get().min(self.max)
        } else {
            0
        }
    }

    fn fits(&self, class: WorkClass, cores: u32) -> bool {
        if class.uses_cores() {
            self.used + cores <= self.max
        } else {
            self.llm_used < 1
        }
    }

    pub(crate) fn higher_waiting(&self, class: WorkClass) -> bool {
        WorkClass::ALL
            .iter()
            .take(class.rank())
            .any(|other| self.waiting[other.rank()] > 0 && self.allowed(*other))
    }

    fn try_grant(&mut self, class: WorkClass, cost: Cost) -> Option<u32> {
        let cores = self.cores_for(class, cost);
        if !self.allowed(class) || !self.fits(class, cores) || self.higher_waiting(class) {
            return None;
        }
        if class.uses_cores() {
            self.used += cores;
        } else {
            self.llm_used += 1;
        }
        Some(cores)
    }
}

pub(crate) struct Admission {
    pub(crate) slots: Mutex<Slots>,
    pub(crate) condvar: Condvar,
    pub(crate) notify: Notify,
}

impl Admission {
    pub(crate) fn new(max: u32, decision: Decision) -> Self {
        Self {
            slots: Mutex::new(Slots {
                decision,
                meeting: false,
                max: max.max(1),
                used: 0,
                llm_used: 0,
                waiting: [0; WorkClass::ALL.len()],
            }),
            condvar: Condvar::new(),
            notify: Notify::new(),
        }
    }

    /// Wakes every waiter to re-check (a release, a new decision, a meeting).
    pub(crate) fn wake(&self) {
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }

    pub(crate) fn try_acquire(self: &Arc<Self>, class: WorkClass, cost: Cost) -> Option<Permit> {
        let cores = lock(&self.slots).try_grant(class, cost)?;
        Some(Permit { admission: Arc::clone(self), class, cores })
    }

    pub(crate) async fn acquire(self: &Arc<Self>, class: WorkClass, cost: Cost) -> Permit {
        let mut registered: Option<Waiting<'_>> = None;
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut slots = lock(&self.slots);
                if let Some(cores) = slots.try_grant(class, cost) {
                    if let Some(mut waiting) = registered.take() {
                        // Counted out here, under the lock already held.
                        waiting.active = false;
                        slots.waiting[class.rank()] -= 1;
                        drop(slots);
                        // Lower classes held back by this waiter may go.
                        self.wake();
                    }
                    return Permit { admission: Arc::clone(self), class, cores };
                }
                if registered.is_none() {
                    slots.waiting[class.rank()] += 1;
                    registered = Some(Waiting { admission: self, class, active: true });
                }
            }
            notified.await;
        }
    }

    pub(crate) fn acquire_until(
        self: &Arc<Self>,
        class: WorkClass,
        cost: Cost,
        deadline: Instant,
    ) -> Option<Permit> {
        let mut slots = lock(&self.slots);
        if let Some(cores) = slots.try_grant(class, cost) {
            return Some(Permit { admission: Arc::clone(self), class, cores });
        }
        slots.waiting[class.rank()] += 1;
        let granted = loop {
            let now = Instant::now();
            if now >= deadline {
                break None;
            }
            slots = match self.condvar.wait_timeout(slots, deadline - now) {
                Ok((guard, _)) => guard,
                Err(poisoned) => poisoned.into_inner().0,
            };
            if let Some(cores) = slots.try_grant(class, cost) {
                break Some(cores);
            }
        };
        slots.waiting[class.rank()] -= 1;
        drop(slots);
        self.wake();
        granted.map(|cores| Permit { admission: Arc::clone(self), class, cores })
    }
}

/// An async waiter that gave up (its future was dropped) leaves the room.
struct Waiting<'a> {
    admission: &'a Arc<Admission>,
    class: WorkClass,
    active: bool,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut slots = lock(&self.admission.slots);
        slots.waiting[self.class.rank()] = slots.waiting[self.class.rank()].saturating_sub(1);
        drop(slots);
        self.admission.wake();
    }
}

/// Leave to run one piece of ML work. Revocable: work checks
/// [`Permit::should_yield`] between batches and drops the permit when told.
/// Dropping it gives the cores back.
pub struct Permit {
    admission: Arc<Admission>,
    class: WorkClass,
    cores: u32,
}

impl std::fmt::Debug for Permit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Permit")
            .field("class", &self.class)
            .field("cores", &self.cores)
            .finish_non_exhaustive()
    }
}

impl Permit {
    /// The class it was granted for.
    #[must_use]
    pub const fn class(&self) -> WorkClass {
        self.class
    }

    /// Cores it holds.
    #[must_use]
    pub const fn cores(&self) -> u32 {
        self.cores
    }

    /// True when the work should stop at the next batch boundary and drop
    /// the permit: its class is no longer allowed (battery, heat, capture
    /// latency), or higher-priority work is waiting for cores.
    #[must_use]
    pub fn should_yield(&self) -> bool {
        let slots = lock(&self.admission.slots);
        !slots.allowed(self.class) || slots.higher_waiting(self.class)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut slots = lock(&self.admission.slots);
        if self.class.uses_cores() {
            slots.used = slots.used.saturating_sub(self.cores);
        } else {
            slots.llm_used = slots.llm_used.saturating_sub(1);
        }
        drop(slots);
        self.admission.wake();
    }
}
