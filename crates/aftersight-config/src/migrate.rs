//! Schema migrations. Version 1 is current and has no earlier step.

use crate::error::ConfigError;

/// Schema version this build reads and writes.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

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
    /// No steps. Version 1 documents pass through.
    pub fn builtin() -> Self {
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
        let mut migrator = Migrator::builtin();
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
            Migrator::migrate_current(toml::from_str("schema_version = 1").unwrap()).unwrap();
        assert_eq!(current["schema_version"].as_integer(), Some(1));

        let missing = Migrator::migrate_current(toml::from_str("schema_version = 0").unwrap());
        assert!(missing.is_err());

        let newer = Migrator::migrate_current(toml::from_str("schema_version = 2").unwrap());
        let display = newer.unwrap_err().to_string();
        assert!(display.contains('2'), "{display}");
        assert!(display.contains("newer"), "{display}");
    }

    #[test]
    fn steps_must_advance_by_one() {
        let mut migrator = Migrator::builtin();
        let error = migrator
            .push(Migration { from_version: 0, to_version: 2, apply: mark_migrated })
            .unwrap_err();
        assert!(error.to_string().contains("one version"));
    }
}
