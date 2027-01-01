//! The wasmtime engine, the linker and the epoch ticker.
//!
//! One [`LensEngine`] per daemon. Its linker holds the `aftersight:lens`
//! imports and `wasi:random/random`, and nothing else: no WASI filesystem,
//! sockets, environment, arguments, stdio, exit or clocks. A component that
//! imports anything else fails at [`LensEngine::load`], before it ever runs:
//! first every import name must be on [`ALLOWED_IMPORTS`] (so even an empty
//! instance import of `wasi:filesystem` is refused), then wasmtime's
//! `instantiate_pre` checks every imported item and its type.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use sha2::{Digest, Sha256};
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{
    Config, Engine, InstanceAllocationStrategy, OptLevel, PoolingAllocationConfig, Strategy,
};

use crate::bindings::wasi_random::RandomOnly;
use crate::bindings::{Lens, LensPre};
use crate::error::LensError;
use crate::host::HostState;
use crate::limits::{
    EPOCH_TICK, MAX_INSTANCES, MAX_MEMORIES, MAX_MEMORY_MB, MAX_TABLES, MAX_TABLE_ELEMENTS,
};

/// The wasmtime release this host is built and reviewed against.
pub const WASMTIME_VERSION: &str = "52.0.1";

/// The only import names a lens may have: the lens interfaces at exactly
/// `0.1.0`, and `wasi:random/random` at any `0.2.x` (wasmtime matches those
/// to the host's `0.2.6`).
pub const ALLOWED_IMPORTS: [&str; 9] = [
    "aftersight:lens/types@0.1.0",
    "aftersight:lens/query@0.1.0",
    "aftersight:lens/storage@0.1.0",
    "aftersight:lens/suggest@0.1.0",
    "aftersight:lens/egress@0.1.0",
    "aftersight:lens/llm@0.1.0",
    "aftersight:lens/log@0.1.0",
    "aftersight:lens/clock@0.1.0",
    "wasi:random/random@0.2",
];

fn import_allowed(name: &str) -> bool {
    // Every entry but the last (the wasi:random prefix) is an exact name.
    ALLOWED_IMPORTS[..ALLOWED_IMPORTS.len() - 1].contains(&name)
        || name.strip_prefix("wasi:random/random@0.2.").is_some_and(|patch| {
            !patch.is_empty() && patch.len() <= 4 && patch.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Largest component accepted, bytes.
pub const MAX_COMPONENT_BYTES: usize = 32 * 1024 * 1024;

/// Most lens instances alive at once (the pool's slots). Lenses run one at a
/// time on their own pool thread; the extra slots cover a run that is still
/// unwinding when the next starts.
const POOL_INSTANCES: u32 = 4;

/// Wasm stack per invocation, bytes.
const MAX_WASM_STACK: usize = 512 * 1024;

fn engine_config() -> Config {
    let mut pool = PoolingAllocationConfig::default();
    let slots = POOL_INSTANCES;
    let as_u32 = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    pool.total_component_instances(slots)
        .total_core_instances(slots * as_u32(MAX_INSTANCES))
        .total_memories(slots * as_u32(MAX_MEMORIES))
        .total_tables(slots * as_u32(MAX_TABLES))
        .max_core_instances_per_component(as_u32(MAX_INSTANCES))
        .max_memories_per_component(as_u32(MAX_MEMORIES))
        .max_tables_per_component(as_u32(MAX_TABLES))
        .max_memory_size(usize::try_from(MAX_MEMORY_MB).unwrap_or(512) * 1024 * 1024)
        .table_elements(MAX_TABLE_ELEMENTS);

    let mut config = Config::new();
    config
        .strategy(Strategy::Cranelift)
        .cranelift_opt_level(OptLevel::Speed)
        .wasm_component_model(true)
        .consume_fuel(true)
        .epoch_interruption(true)
        .max_wasm_stack(MAX_WASM_STACK)
        .allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
    config
}

/// Advances the engine's epoch every [`EPOCH_TICK`] while at least one lens
/// runs, and sleeps otherwise (no idle wakeups).
struct Ticker {
    state: Mutex<TickerState>,
    wake: Condvar,
}

struct TickerState {
    active: usize,
    stop: bool,
}

impl Ticker {
    fn lock(&self) -> std::sync::MutexGuard<'_, TickerState> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn run(&self, engine: &Engine) {
        loop {
            {
                let mut state = self.lock();
                while state.active == 0 && !state.stop {
                    state =
                        self.wake.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if state.stop {
                    return;
                }
            }
            std::thread::sleep(EPOCH_TICK);
            engine.increment_epoch();
        }
    }
}

/// Holds the ticker running while a lens executes.
pub(crate) struct Ticking<'a>(&'a Ticker);

impl Drop for Ticking<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.active = state.active.saturating_sub(1);
    }
}

struct Inner {
    engine: Engine,
    linker: Linker<HostState>,
    ticker: Arc<Ticker>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.ticker.lock().stop = true;
        self.ticker.wake.notify_all();
        let thread = self.thread.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

/// The lens engine. Cheap to clone.
#[derive(Clone)]
pub struct LensEngine {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for LensEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LensEngine").finish_non_exhaustive()
    }
}

impl LensEngine {
    /// Builds the engine and its linker and starts the (idle) ticker thread.
    ///
    /// # Errors
    ///
    /// [`LensError::Engine`] when wasmtime refuses the configuration (for
    /// example, the pool cannot reserve its address space).
    pub fn new() -> Result<Self, LensError> {
        let engine = Engine::new(&engine_config()).map_err(|_| LensError::Engine)?;
        let mut linker = Linker::<HostState>::new(&engine);
        Lens::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |state| state)
            .map_err(|_| LensError::Engine)?;
        RandomOnly::add_to_linker::<HostState, HasSelf<HostState>>(&mut linker, |state| state)
            .map_err(|_| LensError::Engine)?;
        let ticker = Arc::new(Ticker {
            state: Mutex::new(TickerState { active: 0, stop: false }),
            wake: Condvar::new(),
        });
        let thread = {
            let ticker = Arc::clone(&ticker);
            let engine = engine.clone();
            std::thread::Builder::new()
                .name("aftersight-lens-epoch".to_owned())
                .spawn(move || ticker.run(&engine))
                .map_err(|_| LensError::Engine)?
        };
        Ok(Self {
            inner: Arc::new(Inner { engine, linker, ticker, thread: Mutex::new(Some(thread)) }),
        })
    }

    pub(crate) fn engine(&self) -> &Engine {
        &self.inner.engine
    }

    pub(crate) fn tick(&self) -> Ticking<'_> {
        let ticker = &*self.inner.ticker;
        ticker.lock().active += 1;
        ticker.wake.notify_all();
        Ticking(ticker)
    }

    /// Compiles a component from its bytes. Validation is wasmtime's.
    ///
    /// # Errors
    ///
    /// [`LensError::TooLarge`] or [`LensError::Invalid`].
    pub fn compile(&self, wasm: &[u8]) -> Result<Component, LensError> {
        if wasm.len() > MAX_COMPONENT_BYTES {
            return Err(LensError::TooLarge);
        }
        Component::from_binary(&self.inner.engine, wasm).map_err(|_| LensError::Invalid)
    }

    /// Checks every import name against [`ALLOWED_IMPORTS`], every imported
    /// item against the linker, and pre-instantiates.
    ///
    /// # Errors
    ///
    /// [`LensError::UnknownImport`] when the component imports anything the
    /// host does not link, or with a type that does not match; or
    /// [`LensError::Invalid`] when it does not export `handle` with the
    /// world's signature.
    pub(crate) fn prepare(&self, component: &Component) -> Result<LensPre<HostState>, LensError> {
        let ty = component.component_type();
        if ty.imports(&self.inner.engine).any(|(name, _)| !import_allowed(name)) {
            return Err(LensError::UnknownImport);
        }
        let pre =
            self.inner.linker.instantiate_pre(component).map_err(|_| LensError::UnknownImport)?;
        LensPre::new(pre).map_err(|_| LensError::Invalid)
    }

    /// The names of a component's imports (instance names such as
    /// `aftersight:lens/egress@0.1.0`).
    pub(crate) fn import_names(&self, component: &Component) -> Vec<String> {
        component
            .component_type()
            .imports(&self.inner.engine)
            .map(|(name, _)| name.to_owned())
            .collect()
    }

    /// The part of a cache key that changes with the engine: the wasmtime
    /// version, the target architecture, and wasmtime's own compatibility
    /// hash (compiler settings and the CPU features it detected).
    #[must_use]
    pub fn compatibility_key(&self) -> [u8; 32] {
        struct ShaHasher(Sha256);
        impl std::hash::Hasher for ShaHasher {
            fn finish(&self) -> u64 {
                0
            }
            fn write(&mut self, bytes: &[u8]) {
                self.0.update(bytes);
            }
        }
        let mut hasher = ShaHasher(Sha256::new());
        hasher.0.update(b"aftersight/lens-engine/v1\0");
        hasher.0.update(WASMTIME_VERSION.as_bytes());
        hasher.0.update(b"\0");
        hasher.0.update(std::env::consts::ARCH.as_bytes());
        hasher.0.update(b"\0");
        std::hash::Hash::hash(&self.inner.engine.precompile_compatibility_hash(), &mut hasher);
        hasher.0.finalize().into()
    }
}
