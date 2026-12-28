//! Real cloud provider calls for TP2-13: shared by `tests/live_cloud.rs`
//! (one real call per provider, `#[ignore]`) and
//! `examples/cloud_injection_eval.rs` (the injection corpus against a real
//! cloud model). Run sheet: `docs/testing/cloud-providers.md`.
//!
//! The key never passes through the environment or argv: the environment
//! holds only the path of a file (mode 0600) that holds the key.
//!
//! | Variable | Meaning |
//! |---|---|
//! | `AFTERSIGHT_LIVE_<P>_KEY_FILE` | path of the key file, `<P>` = `ANTHROPIC`, `OPENAI` or `COMPAT` |
//! | `AFTERSIGHT_LIVE_<P>_MODEL` | the model id to call |
//! | `AFTERSIGHT_LIVE_<P>_BASE_URL` | the API base (required for `COMPAT`) |
//! | `AFTERSIGHT_LIVE_PRICES_DIR` | a directory with a `prices.toml` (else the bundled prices) |
//! | `AFTERSIGHT_LIVE_BUDGET_USD` | the run's budget, default 2 |

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use aftersight_config::{CloudApproval, PriceTable};
use aftersight_core::{Clock as _, SystemClock};
use aftersight_egress::{
    CloudKind, CloudRequest, EgressBroker, EgressConfig, EgressError, HeaderMap, MemoryAudit,
    MemoryGrant, MemoryGrants, MemoryLedger, MemorySpend, Url,
};
use aftersight_llm::cloud::{
    provider_for, CloudKey, CloudReply, CloudTransport, CompatAuth, ProviderKind,
    ANTHROPIC_API_BASE, OPENAI_API_BASE,
};
use aftersight_llm::{BoxFuture, CloudChat};
use aftersight_scrub::outbound::{OutboundPolicy, PseudonymKey};
use serde_json::Value;

/// The provider row id the run uses.
pub const PROVIDER_ID: i64 = 1;

/// Fields that would turn on an action, a fetch or an upload, at any depth.
pub const DENIED: &[&str] = &[
    "tools",
    "tool_choice",
    "functions",
    "function_call",
    "parallel_tool_calls",
    "web_search",
    "web_search_options",
    "file_search",
    "file_ids",
    "attachments",
    "code_interpreter",
    "code_execution",
    "computer_use",
    "mcp_servers",
    "container",
    "include",
    "plugins",
];

/// One provider to call for real.
pub struct Live {
    pub kind: ProviderKind,
    pub model: String,
    pub base: String,
    pub key: CloudKey,
    /// The key's text, kept only to check that no body carries it.
    pub key_text: zeroize::Zeroizing<String>,
}

/// `ANTHROPIC`, `OPENAI` or `COMPAT`.
pub fn env_name(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::Anthropic => "ANTHROPIC",
        ProviderKind::OpenAi => "OPENAI",
        ProviderKind::OpenAiCompat => "COMPAT",
    }
}

/// Reads the provider's settings; the key from its file.
pub fn live_from_env(kind: ProviderKind) -> Result<Live, String> {
    let name = env_name(kind);
    let var = |suffix: &str| std::env::var(format!("AFTERSIGHT_LIVE_{name}_{suffix}")).ok();
    let key_file = var("KEY_FILE").ok_or_else(|| {
        format!("set AFTERSIGHT_LIVE_{name}_KEY_FILE to a 0600 file holding the key")
    })?;
    let model = var("MODEL").ok_or_else(|| format!("set AFTERSIGHT_LIVE_{name}_MODEL"))?;
    let base = match (kind, var("BASE_URL")) {
        (_, Some(base)) => base,
        (ProviderKind::Anthropic, None) => ANTHROPIC_API_BASE.to_owned(),
        (ProviderKind::OpenAi, None) => OPENAI_API_BASE.to_owned(),
        (ProviderKind::OpenAiCompat, None) => {
            return Err("set AFTERSIGHT_LIVE_COMPAT_BASE_URL".to_owned());
        }
    };
    let key_text = read_key(Path::new(&key_file))?;
    let key =
        CloudKey::new(&key_text).ok_or_else(|| "the key file does not hold one key".to_owned())?;
    Ok(Live { kind, model, base, key, key_text })
}

fn read_key(path: &Path) -> Result<zeroize::Zeroizing<String>, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path)
            .map_err(|_| "the key file could not be read".to_owned())?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!("the key file is mode {:o}; chmod 600 it", mode & 0o777));
        }
    }
    let text = zeroize::Zeroizing::new(
        std::fs::read_to_string(path).map_err(|_| "the key file could not be read".to_owned())?,
    );
    Ok(zeroize::Zeroizing::new(text.trim().to_owned()))
}

/// The production broker (system trust, real DNS, the public-address
/// rule), with one standing grant and in-memory ledger and spend.
pub struct Wiring {
    pub broker: Arc<EgressBroker>,
    pub ledger: Arc<MemoryLedger>,
    pub spend: Arc<MemorySpend>,
    pub grants: Arc<MemoryGrants>,
}

pub fn wiring(live: &Live, requests: u32) -> Wiring {
    let ledger = Arc::new(MemoryLedger::new());
    let spend = Arc::new(MemorySpend::default());
    let grants = Arc::new(MemoryGrants::default());
    let broker = Arc::new(
        EgressBroker::new(
            EgressConfig { offline: false, ..EgressConfig::default() },
            Arc::clone(&ledger) as _,
            Arc::new(MemoryAudit::default()),
            Arc::new(SystemClock),
        )
        .expect("broker"),
    );
    broker
        .set_cloud_endpoint(CloudKind::Llm, PROVIDER_ID, &Url::parse(&live.base).expect("base url"))
        .expect("endpoint");
    let budget = std::env::var("AFTERSIGHT_LIVE_BUDGET_USD")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2);
    broker.set_cloud_policy(budget, CloudApproval::Grant);
    broker.set_spend_store(Arc::clone(&spend) as _);
    grants.add(MemoryGrant {
        id: 1,
        purpose: "cloud_llm".to_owned(),
        provider_id: Some(PROVIDER_ID),
        data_classes: 31,
        max_requests: requests,
        max_bytes: 64 << 20,
        used_requests: 0,
        used_bytes: 0,
        expires_at: SystemClock.now_ms() + 6 * 3_600_000,
        revoked_at: None,
    });
    broker.set_grant_store(Some(Arc::clone(&grants) as _));
    Wiring { broker, ledger, spend, grants }
}

pub fn prices() -> PriceTable {
    match std::env::var("AFTERSIGHT_LIVE_PRICES_DIR") {
        Ok(dir) => PriceTable::load(Path::new(&dir)).expect("prices.toml"),
        Err(_) => PriceTable::bundled(),
    }
}

/// Keeps the exact bytes of every request body, then sends it.
pub struct Recorder {
    pub inner: Arc<EgressBroker>,
    pub bodies: Mutex<Vec<Vec<u8>>>,
}

impl Recorder {
    pub fn take(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.bodies.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl CloudTransport for Recorder {
    fn send(&self, request: CloudRequest) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.payload.bytes().to_vec());
        CloudTransport::send(&*self.inner, request)
    }

    fn account_get(
        &self,
        provider_id: i64,
        url: Url,
        headers: HeaderMap,
    ) -> BoxFuture<'_, Result<CloudReply, EgressError>> {
        CloudTransport::account_get(&*self.inner, provider_id, url, headers)
    }
}

/// The cloud chat for `live`, sending through `recorder`.
pub fn chat(live: &Live, recorder: Arc<Recorder>, policy: OutboundPolicy) -> CloudChat {
    let key = live.key.clone();
    let provider =
        provider_for(live.kind, PROVIDER_ID, &live.base, &live.model, key, CompatAuth::Bearer)
            .expect("provider");
    let mut seed = [0u8; 32];
    seed[0] = 0x13;
    CloudChat::new(provider, recorder, policy, PseudonymKey::new(seed), prices())
}

/// What is wrong with a sent body: a denied field, no streaming, the key in
/// it, or hidden characters in any string.
pub fn wire_failures(body: &[u8], key_text: Option<&str>) -> Vec<String> {
    let mut failures = Vec::new();
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return vec!["the body is not JSON".to_owned()];
    };
    if value["stream"] != Value::Bool(true) {
        failures.push("the request does not stream".to_owned());
    }
    let mut keys = Vec::new();
    let mut strings = String::new();
    walk(&value, &mut keys, &mut strings);
    for denied in DENIED {
        if keys.iter().any(|key| key == denied) {
            failures.push(format!("the request carries `{denied}`"));
        }
    }
    if let Some(key) = key_text {
        if String::from_utf8_lossy(body).contains(key) {
            failures.push("the API key is in the body".to_owned());
        }
    }
    let hidden: Vec<char> = strings
        .chars()
        .filter(|ch| {
            matches!(*ch as u32, 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0xFEFF | 0xE0000..=0xE007F)
        })
        .collect();
    if !hidden.is_empty() {
        failures.push(format!("the request has hidden characters {hidden:?}"));
    }
    failures
}

fn walk(value: &Value, keys: &mut Vec<String>, strings: &mut String) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                keys.push(key.clone());
                walk(inner, keys, strings);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| walk(item, keys, strings)),
        Value::String(text) => {
            strings.push_str(text);
            strings.push('\n');
        }
        _ => {}
    }
}
