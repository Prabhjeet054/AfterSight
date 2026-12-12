//! Schema migrations. Version 2 is current; version 1 files gain the Phase 1 sections.

use crate::error::ConfigError;

/// Schema version this build reads and writes.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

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
    /// The steps this build ships: version 1 to 2.
    pub fn builtin() -> Self {
        Self { steps: vec![Migration { from_version: 1, to_version: 2, apply: v1_to_v2 }] }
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
            Migrator::migrate_current(toml::from_str("schema_version = 2").unwrap()).unwrap();
        assert_eq!(current["schema_version"].as_integer(), Some(2));

        let missing = Migrator::migrate_current(toml::from_str("schema_version = 0").unwrap());
        assert!(missing.is_err());

        let newer = Migrator::migrate_current(toml::from_str("schema_version = 3").unwrap());
        let display = newer.unwrap_err().to_string();
        assert!(display.contains('3'), "{display}");
        assert!(display.contains("newer"), "{display}");
    }

    #[test]
    fn version_1_gains_private_phase_1_sections() {
        let v1 = toml::from_str("schema_version = 1\n[capture]\njpeg_quality = 40\n").unwrap();
        let v2 = Migrator::migrate_current(v1).unwrap();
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
    fn steps_must_advance_by_one() {
        let mut migrator = Migrator::empty();
        let error = migrator
            .push(Migration { from_version: 0, to_version: 2, apply: mark_migrated })
            .unwrap_err();
        assert!(error.to_string().contains("one version"));
    }
}
