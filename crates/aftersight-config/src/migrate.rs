//! Schema migrations. Version 3 is current. Version 1 files gain the Phase 1
//! sections; version 2 files gain the Phase 2 sections.

use crate::error::ConfigError;

/// Schema version this build reads and writes.
pub const CURRENT_SCHEMA_VERSION: u32 = 4;

/// One step from `from_version` to `to_version`.
pub struct Migration {
    /// Version the step accepts.
    pub from_version: u32,
    /// Version the step produces. This is `from_version + 1`.
    pub to_version: u32,
    /// Rewrites a TOML document. The runner sets `schema_version` afterward.
    pub apply: fn(toml::Value) -> Result<toml::Value, ConfigError>,
}

/// Ordered schema steps.
#[derive(Default)]
pub struct Migrator {
    steps: Vec<Migration>,
}

impl Migrator {
    /// The steps this build ships: version 1 to 2, and 2 to 3.
    pub fn builtin() -> Self {
        Self {
            steps: vec![
                Migration { from_version: 1, to_version: 2, apply: v1_to_v2 },
                Migration { from_version: 2, to_version: 3, apply: v2_to_v3 },
                Migration { from_version: 3, to_version: 4, apply: v3_to_v4 },
            ],
        }
    }

    /// No steps, for building a custom chain.
    pub fn empty() -> Self {
        Self { steps: Vec::new() }
    }

    /// Adds a step. Versions must be adjacent, and each source version unique.
    pub fn push(&mut self, migration: Migration) -> Result<(), ConfigError> {
        if migration.to_version != migration.from_version.saturating_add(1) {
            return Err(ConfigError::Schema {
                found: Some(migration.from_version),
                message: "a migration must advance the schema by one version",
            });
        }
        if self.steps.iter().any(|step| step.from_version == migration.from_version) {
            return Err(ConfigError::Schema {
                found: Some(migration.from_version),
                message: "two migrations start at the same schema version",
            });
        }
        self.steps.push(migration);
        Ok(())
    }

    /// Walks `document` forward to `target`.
    ///
    /// A missing `schema_version` is treated as `target`, so a partial file is
    /// current rather than ancient. A newer file is rejected instead of guessed.
    pub fn run(&self, mut document: toml::Value, target: u32) -> Result<toml::Value, ConfigError> {
        let version = {
            let Some(table) = document.as_table_mut() else {
                return Err(ConfigError::Schema {
                    found: None,
                    message: "settings document must be a table",
                });
            };
            let version = match table.get("schema_version") {
                None => target,
                Some(toml::Value::Integer(value)) => match u32::try_from(*value) {
                    Ok(version) => version,
                    Err(_) => {
                        return Err(ConfigError::Schema {
                            found: None,
                            message: "schema_version must be an integer this build can store",
                        });
                    }
                },
                Some(_) => {
                    return Err(ConfigError::Schema {
                        found: None,
                        message: "schema_version must be an integer",
                    });
                }
            };
            if version > target {
                return Err(ConfigError::Schema {
                    found: Some(version),
                    message: "settings were written by a newer Aftersight",
                });
            }
            table.insert("schema_version".to_string(), toml::Value::Integer(i64::from(version)));
            version
        };

        let mut version = version;
        while version < target {
            let Some(step) = self.steps.iter().find(|step| step.from_version == version) else {
                return Err(ConfigError::Schema {
                    found: Some(version),
                    message: "no migration for this schema version",
                });
            };
            document = (step.apply)(document)?;
            version = step.to_version;
            let Some(table) = document.as_table_mut() else {
                return Err(ConfigError::Schema {
                    found: Some(version),
                    message: "migration did not return a table",
                });
            };
            table.insert("schema_version".to_string(), toml::Value::Integer(i64::from(version)));
        }
        Ok(document)
    }
}

/// Version 1 had no audio, consent, search, llm, or governor sections.
///
/// The step writes the private choices explicitly: audio off, consent unset,
/// chat off. A version 1 file cannot hold these tables (unknown keys were
/// errors), so one that does is refused rather than merged.
fn v1_to_v2(mut document: toml::Value) -> Result<toml::Value, ConfigError> {
    let Some(table) = document.as_table_mut() else {
        return Err(ConfigError::Schema {
            found: Some(1),
            message: "settings document must be a table",
        });
    };
    for section in ["audio", "consent", "search", "llm", "governor"] {
        if table.contains_key(section) {
            return Err(ConfigError::Schema {
                found: Some(1),
                message: "a version 1 file cannot contain Phase 1 sections",
            });
        }
    }
    let mut audio = toml::map::Map::new();
    audio.insert("enabled".to_owned(), toml::Value::Boolean(false));
    table.insert("audio".to_owned(), toml::Value::Table(audio));
    let mut consent = toml::map::Map::new();
    consent.insert(
        "jurisdiction".to_owned(),
        toml::Value::String(crate::phase1::JURISDICTION_UNSET.to_owned()),
    );
    table.insert("consent".to_owned(), toml::Value::Table(consent));
    let mut llm = toml::map::Map::new();
    llm.insert("enabled".to_owned(), toml::Value::Boolean(false));
    table.insert("llm".to_owned(), toml::Value::Table(llm));
    Ok(document)
}

/// Sections and MCP keys that did not exist in version 2.
const PHASE_2_SECTIONS: [&str; 6] = ["egress", "cloud", "lenses", "memory", "vision", "platform"];
const PHASE_2_MCP_KEYS: [&str; 3] = ["share_people", "share_entities", "visual_search"];

/// Version 2 had no egress, cloud, lens, memory, vision, or platform sections.
///
/// The step writes the private choices explicitly, so an upgraded file says
/// what it means: Offline mode on, no cloud provider, a zero cloud budget,
/// unsigned lenses refused, suggestions off, people hidden from MCP. Everything
/// else takes its default. A version 2 file could not hold these keys (unknown
/// keys were errors), so one that does is refused rather than merged.
fn v2_to_v3(mut document: toml::Value) -> Result<toml::Value, ConfigError> {
    let Some(table) = document.as_table_mut() else {
        return Err(ConfigError::Schema {
            found: Some(2),
            message: "settings document must be a table",
        });
    };
    let smuggled_mcp = table
        .get("mcp")
        .and_then(toml::Value::as_table)
        .is_some_and(|mcp| PHASE_2_MCP_KEYS.iter().any(|key| mcp.contains_key(*key)));
    if smuggled_mcp || PHASE_2_SECTIONS.iter().any(|section| table.contains_key(*section)) {
        return Err(ConfigError::Schema {
            found: Some(2),
            message: "a version 2 file cannot contain Phase 2 settings",
        });
    }
    let section = |pairs: &[(&str, toml::Value)]| {
        toml::Value::Table(pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect())
    };
    let off = toml::Value::Boolean(false);
    let none = toml::Value::String("none".to_owned());
    table.insert(
        "egress".to_owned(),
        section(&[
            ("offline_mode", toml::Value::Boolean(true)),
            ("proxy", none.clone()),
            ("update_checks", off.clone()),
            (
                "max_bytes_per_hour",
                toml::Value::Integer(
                    i64::try_from(crate::phase2::DEFAULT_EGRESS_BYTES_PER_HOUR).unwrap_or(i64::MAX),
                ),
            ),
        ]),
    );
    table.insert(
        "cloud".to_owned(),
        section(&[
            ("llm_provider", none.clone()),
            ("stt_provider", none),
            ("send_audio_transcripts", off.clone()),
            ("monthly_budget_usd", toml::Value::Integer(0)),
        ]),
    );
    table.insert("lenses".to_owned(), section(&[("allow_unsigned", off.clone())]));
    table.insert("memory".to_owned(), section(&[("suggestions_enabled", off.clone())]));
    if let Some(mcp) = table.get_mut("mcp").and_then(toml::Value::as_table_mut) {
        mcp.insert("share_people".to_owned(), off);
    } else {
        table.insert("mcp".to_owned(), section(&[("share_people", off)]));
    }
    add_windows_exclusions(table);
    Ok(document)
}

/// Linux capture keys that did not exist in version 3.
const LINUX_CAPTURE_KEYS: [&str; 2] = ["capture_mode", "skip_while_excluded_visible"];

/// Version 4 (P2-09, Linux capture) adds Linux app ids to the default
/// exclusions and two Linux capture keys, which take their defaults. A
/// version 3 file could not hold those keys, so one that does is refused.
fn v3_to_v4(mut document: toml::Value) -> Result<toml::Value, ConfigError> {
    let Some(table) = document.as_table_mut() else {
        return Err(ConfigError::Schema {
            found: Some(3),
            message: "settings document must be a table",
        });
    };
    let smuggled = table
        .get("platform")
        .and_then(|platform| platform.get("linux"))
        .and_then(toml::Value::as_table)
        .is_some_and(|linux| LINUX_CAPTURE_KEYS.iter().any(|key| linux.contains_key(*key)));
    if smuggled {
        return Err(ConfigError::Schema {
            found: Some(3),
            message: "a version 3 file cannot contain Linux capture settings",
        });
    }
    add_exclusions(table, crate::settings::LINUX_DEFAULT_EXCLUDED_APPS);
    Ok(document)
}

/// Version 3 adds Windows image names to the default exclusions.
fn add_windows_exclusions(table: &mut toml::map::Map<String, toml::Value>) {
    add_exclusions(table, crate::settings::WINDOWS_DEFAULT_EXCLUDED_IMAGES);
}

/// A file that lists its exclusions gains the `defaults` it lacks, before
/// the banking placeholder when it has one, so the upgrade keeps the
/// default order and is not reported as the file dropping defaults.
fn add_exclusions(table: &mut toml::map::Map<String, toml::Value>, defaults: &[&str]) {
    let Some(list) = table
        .get_mut("privacy")
        .and_then(toml::Value::as_table_mut)
        .and_then(|privacy| privacy.get_mut("excluded_bundle_ids"))
        .and_then(toml::Value::as_array_mut)
    else {
        return;
    };
    let missing: Vec<toml::Value> = defaults
        .iter()
        .filter(|image| !list.iter().any(|have| have.as_str() == Some(**image)))
        .map(|image| toml::Value::String((*image).to_owned()))
        .collect();
    let at = list
        .iter()
        .position(|have| have.as_str() == Some("placeholder.banking.app"))
        .unwrap_or(list.len());
    list.splice(at..at, missing);
}

impl Migrator {
    pub(crate) fn migrate_current(document: toml::Value) -> Result<toml::Value, ConfigError> {
        Self::builtin().run(document, CURRENT_SCHEMA_VERSION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark_migrated(mut document: toml::Value) -> Result<toml::Value, ConfigError> {
        let table = document.as_table_mut().expect("document is a table");
        table.insert("migrated".to_string(), toml::Value::Boolean(true));
        Ok(document)
    }

    #[test]
    fn a_step_advances_the_document_and_the_version() {
        let mut migrator = Migrator::empty();
        migrator.push(Migration { from_version: 0, to_version: 1, apply: mark_migrated }).unwrap();
        let document = toml::Value::Table(toml::map::Map::from_iter([(
            "schema_version".to_string(),
            toml::Value::Integer(0),
        )]));
        let migrated = migrator.run(document, 1).unwrap();
        assert_eq!(migrated["schema_version"].as_integer(), Some(1));
        assert_eq!(migrated["migrated"].as_bool(), Some(true));
    }

    #[test]
    fn a_gap_and_a_future_version_are_rejected() {
        let current =
            Migrator::migrate_current(toml::from_str("schema_version = 4").unwrap()).unwrap();
        assert_eq!(current["schema_version"].as_integer(), Some(4));

        let missing = Migrator::migrate_current(toml::from_str("schema_version = 0").unwrap());
        assert!(missing.is_err());

        let newer = Migrator::migrate_current(toml::from_str("schema_version = 5").unwrap());
        let display = newer.unwrap_err().to_string();
        assert!(display.contains('5'), "{display}");
        assert!(display.contains("newer"), "{display}");
    }

    #[test]
    fn version_1_gains_private_phase_1_sections() {
        let v1 = toml::from_str("schema_version = 1\n[capture]\njpeg_quality = 40\n").unwrap();
        let v2 = Migrator::builtin().run(v1, 2).unwrap();
        assert_eq!(v2["schema_version"].as_integer(), Some(2));
        assert_eq!(v2["capture"]["jpeg_quality"].as_integer(), Some(40));
        assert_eq!(v2["audio"]["enabled"].as_bool(), Some(false));
        assert_eq!(v2["consent"]["jurisdiction"].as_str(), Some("unset"));
        assert_eq!(v2["llm"]["enabled"].as_bool(), Some(false));
    }

    #[test]
    fn a_version_1_file_with_phase_1_sections_is_refused() {
        let smuggled = toml::from_str("schema_version = 1\n[audio]\nenabled = true\n").unwrap();
        let error = Migrator::migrate_current(smuggled).unwrap_err().to_string();
        assert!(error.contains("Phase 1"), "{error}");
    }

    #[test]
    fn version_1_walks_through_version_2_to_3() {
        let v1 = toml::from_str("schema_version = 1\n[capture]\njpeg_quality = 40\n").unwrap();
        let v3 = Migrator::migrate_current(v1).unwrap();
        assert_eq!(v3["schema_version"].as_integer(), Some(4));
        assert_eq!(v3["audio"]["enabled"].as_bool(), Some(false));
        assert_eq!(v3["egress"]["offline_mode"].as_bool(), Some(true));
    }

    #[test]
    fn version_2_gains_private_phase_2_sections() {
        let v2 = toml::from_str(
            "schema_version = 2\n[llm]\nenabled = true\n[mcp]\nshare_speaker_names = true\n",
        )
        .unwrap();
        let v3 = Migrator::migrate_current(v2).unwrap();
        assert_eq!(v3["schema_version"].as_integer(), Some(4));
        assert_eq!(v3["llm"]["enabled"].as_bool(), Some(true));
        assert_eq!(v3["mcp"]["share_speaker_names"].as_bool(), Some(true));
        assert_eq!(v3["mcp"]["share_people"].as_bool(), Some(false));
        assert_eq!(v3["egress"]["offline_mode"].as_bool(), Some(true));
        assert_eq!(v3["egress"]["update_checks"].as_bool(), Some(false));
        assert_eq!(v3["cloud"]["llm_provider"].as_str(), Some("none"));
        assert_eq!(v3["cloud"]["stt_provider"].as_str(), Some("none"));
        assert_eq!(v3["cloud"]["monthly_budget_usd"].as_integer(), Some(0));
        assert_eq!(v3["lenses"]["allow_unsigned"].as_bool(), Some(false));
        assert_eq!(v3["memory"]["suggestions_enabled"].as_bool(), Some(false));
    }

    #[test]
    fn a_version_2_file_with_phase_2_settings_is_refused() {
        for smuggled in [
            "schema_version = 2\n[egress]\noffline_mode = false\n",
            "schema_version = 2\n[cloud]\nllm_provider = \"openai\"\n",
            "schema_version = 2\n[mcp]\nshare_people = true\n",
        ] {
            let error = Migrator::migrate_current(toml::from_str(smuggled).unwrap())
                .unwrap_err()
                .to_string();
            assert!(error.contains("Phase 2"), "{error}");
        }
    }

    #[test]
    fn steps_must_advance_by_one() {
        let mut migrator = Migrator::empty();
        let error = migrator
            .push(Migration { from_version: 0, to_version: 2, apply: mark_migrated })
            .unwrap_err();
        assert!(error.to_string().contains("one version"));
    }
}
