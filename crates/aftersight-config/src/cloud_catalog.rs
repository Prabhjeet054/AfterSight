//! What the settings screen shows about each cloud chat provider (ADR 0047):
//! the model preselected in the picker, and links to the provider's own pages
//! on API data retention and training. `data/cloud-providers.toml`, reviewed
//! for every release. No model name appears in code.

use serde::Deserialize;

/// The bundled catalog.
pub const BUNDLED_CLOUD_PROVIDERS: &str = include_str!("../data/cloud-providers.toml");

/// One provider kind.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloudProviderInfo {
    /// `cloud_providers.kind`: `anthropic`, `openai` or `openai_compat`.
    pub kind: String,
    /// Display name.
    pub name: String,
    /// Preselected in the model picker; the user confirms a model from the
    /// provider's own list.
    #[serde(default)]
    pub suggested_model: Option<String>,
    /// The provider's own retention and training pages. Shown as links.
    #[serde(default)]
    pub policy_urls: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: u32,
    provider: Vec<CloudProviderInfo>,
}

/// The catalog.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudCatalog {
    providers: Vec<CloudProviderInfo>,
}

impl CloudCatalog {
    /// The bundled catalog. Empty if the bundled file were invalid, which a
    /// test rules out.
    #[must_use]
    pub fn bundled() -> Self {
        toml::from_str::<File>(BUNDLED_CLOUD_PROVIDERS)
            .ok()
            .filter(|file| file.schema_version == 1)
            .map(|file| Self { providers: file.provider })
            .unwrap_or_default()
    }

    /// Every provider kind, in file order.
    #[must_use]
    pub fn providers(&self) -> &[CloudProviderInfo] {
        &self.providers
    }

    /// The entry for `kind`.
    #[must_use]
    pub fn get(&self, kind: &str) -> Option<&CloudProviderInfo> {
        self.providers.iter().find(|provider| provider.kind == kind)
    }
}

#[cfg(test)]
mod tests {
    use super::CloudCatalog;
    use crate::PriceTable;

    #[test]
    fn the_bundled_catalog_names_every_provider_with_https_links_and_priced_suggestions() {
        let catalog = CloudCatalog::bundled();
        let kinds: Vec<&str> = catalog.providers().iter().map(|p| p.kind.as_str()).collect();
        assert_eq!(kinds, ["anthropic", "openai", "openai_compat", "stt_openai", "stt_deepgram"]);
        let prices = PriceTable::bundled();
        for provider in catalog.providers() {
            for url in &provider.policy_urls {
                assert!(url.starts_with("https://"), "{url}");
            }
            if let Some(model) = &provider.suggested_model {
                let priced = if provider.kind.starts_with("stt_") {
                    prices.stt_price(&provider.kind, model).is_some()
                } else {
                    prices.price(&provider.kind, model).is_some()
                };
                assert!(priced, "{model} has no price");
            }
        }
        assert!(catalog.get("openai_compat").expect("compat").suggested_model.is_none());
    }
}
