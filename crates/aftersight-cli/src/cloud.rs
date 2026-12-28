//! `aftersight cloud`: cloud chat providers (P2-13).
//!
//! `set-key` reads the API key from the terminal with echo off, or with
//! `--stdin` from one line of stdin. It is never an argument or an
//! environment variable, is held in a `secrecy` box, sent once to the
//! daemon over the owner-only socket, and dropped. The daemon checks it
//! with the provider's model list (no user content) before storing it in
//! `secrets.db`; it is never printed.

use aftersight_api::Scope;
use serde::Serialize;

use crate::auth;
use crate::cli::{CloudAction, CloudSetKeyArgs};
use crate::exit::Failure;
use crate::output::{self, JSON_VERSION};
use crate::term::clean;
use crate::unlock::{read_hidden, read_stdin_line};

pub async fn run(action: CloudAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        CloudAction::Providers => {
            let list = client.cloud_providers().await?;
            let providers: Vec<ProviderView> = list
                .providers
                .iter()
                .map(|provider| ProviderView {
                    id: provider.id,
                    kind: provider.kind.clone(),
                    model: provider.model.clone(),
                    has_key: provider.has_key,
                    enabled: provider.enabled,
                    private_gateway: provider.private_gateway,
                })
                .collect();
            if json {
                return output::json(&ProvidersView { version: JSON_VERSION, providers });
            }
            if providers.is_empty() {
                println!("No cloud providers. Add one in the desktop app (Settings, Cloud).");
            }
            for provider in &providers {
                println!(
                    "{}  {}  model {}  key {}{}{}",
                    provider.id,
                    provider.kind,
                    provider
                        .model
                        .as_deref()
                        .map_or_else(|| "not chosen".to_owned(), |m| clean(m, 64)),
                    if provider.has_key { "stored" } else { "missing" },
                    if provider.enabled { "" } else { "  (not ready)" },
                    if provider.private_gateway { "  private gateway" } else { "" },
                );
            }
            Ok(())
        }
        CloudAction::SetKey(args) => set_key(&client, &args, json).await,
    }
}

async fn set_key(
    client: &aftersight_api::LocalClient,
    args: &CloudSetKeyArgs,
    json: bool,
) -> Result<(), Failure> {
    let id = match args.provider {
        Some(id) => id,
        None => {
            let list = client.cloud_providers().await?;
            match list.providers.as_slice() {
                [only] => only.id,
                [] => {
                    return Err(Failure::usage("no cloud provider is configured")
                        .with_fix("Add one in the desktop app (Settings, Cloud)."))
                }
                _ => {
                    return Err(Failure::usage("more than one cloud provider is configured")
                        .with_fix("Pass --provider <id>; see `aftersight cloud providers`."))
                }
            }
        }
    };
    let key = if args.stdin { read_stdin_line()? } else { read_hidden("API key: ")? };
    let stored = client.set_cloud_key(id, &key).await;
    drop(key);
    let stored = stored?;
    if json {
        return output::json(&KeyStored {
            version: JSON_VERSION,
            id: stored.provider.id,
            models: stored.models,
            enabled: stored.provider.enabled,
        });
    }
    println!(
        "Key stored for provider {}. It lists {} models.{}",
        stored.provider.id,
        stored.models,
        if stored.provider.enabled { "" } else { " Choose a model in the desktop app." }
    );
    Ok(())
}

#[derive(Serialize)]
struct ProvidersView {
    version: u32,
    providers: Vec<ProviderView>,
}

#[derive(Serialize)]
struct ProviderView {
    id: i64,
    kind: String,
    model: Option<String>,
    has_key: bool,
    enabled: bool,
    private_gateway: bool,
}

#[derive(Serialize)]
struct KeyStored {
    version: u32,
    id: i64,
    models: u64,
    enabled: bool,
}
