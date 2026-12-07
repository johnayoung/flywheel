use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flywheel_core::store::{HarnessStore, StoreError};

pub use flywheel_core::store::DEFAULT_PARTITION;

use crate::claims::{ClaimStore, SqliteClaimStore};
use crate::store_factory::StoreConfigError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreConfig {
    pub backend: String,
    pub db_path: PathBuf,
    pub schema: Option<String>,
    pub dsn: Option<Dsn>,
    pub project_id: String,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Dsn(String);

impl Dsn {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Dsn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Dsn(<redacted>)")
    }
}

impl StoreConfig {
    pub fn sqlite(db_path: impl Into<PathBuf>) -> Self {
        Self {
            backend: DEFAULT_BACKEND.to_owned(),
            db_path: db_path.into(),
            schema: None,
            dsn: None,
            project_id: DEFAULT_PARTITION.to_owned(),
        }
    }

    pub fn with_project_id(mut self, project_id: impl Into<String>) -> Self {
        self.project_id = project_id.into();
        self
    }
}

pub const DEFAULT_BACKEND: &str = "sqlite";

pub type Environ = BTreeMap<String, String>;

pub fn environ_from_process() -> Environ {
    std::env::vars().collect()
}

#[derive(Debug, Clone, Copy)]
pub struct BuildRequest<'a> {
    pub config: &'a StoreConfig,
    pub environ: &'a Environ,
}

pub type SqliteCoreOpener =
    Arc<dyn Fn(&Path, &str) -> Result<Arc<dyn HarnessStore>, StoreError> + Send + Sync>;

pub type CoreStoreBuilder =
    Arc<dyn Fn(&BuildRequest<'_>) -> Result<Arc<dyn HarnessStore>, StoreConfigError> + Send + Sync>;

pub type ClaimStoreBuilder =
    Arc<dyn Fn(&BuildRequest<'_>) -> Result<Arc<dyn ClaimStore>, StoreConfigError> + Send + Sync>;

#[derive(Clone)]
pub struct BackendSpec<B> {
    pub name: String,
    pub summary: String,
    pub build: B,
}

impl<B> BackendSpec<B> {
    pub fn new(name: impl Into<String>, summary: impl Into<String>, build: B) -> Self {
        Self {
            name: name.into(),
            summary: summary.into(),
            build,
        }
    }
}

impl<B> fmt::Debug for BackendSpec<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackendSpec")
            .field("name", &self.name)
            .field("summary", &self.summary)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegistryError {
    #[error("unknown {family} {name:?}; registered: {}", known_display(.known))]
    Unknown {
        family: String,
        name: String,
        known: Vec<String>,
    },
    #[error("{family} {name:?} is already registered")]
    Duplicate { family: String, name: String },
}

fn known_display(known: &[String]) -> String {
    if known.is_empty() {
        "(none)".to_owned()
    } else {
        known
            .iter()
            .map(|k| format!("{k:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone)]
pub struct Registry<B> {
    family: String,
    specs: BTreeMap<String, BackendSpec<B>>,
}

impl<B> fmt::Debug for Registry<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("family", &self.family)
            .field("names", &self.names())
            .finish()
    }
}

impl<B> Registry<B> {
    pub fn new(family: impl Into<String>) -> Self {
        Self {
            family: family.into(),
            specs: BTreeMap::new(),
        }
    }

    pub fn family(&self) -> &str {
        &self.family
    }

    pub fn register(&mut self, spec: BackendSpec<B>) -> Result<(), RegistryError> {
        if self.specs.contains_key(&spec.name) {
            return Err(RegistryError::Duplicate {
                family: self.family.clone(),
                name: spec.name,
            });
        }
        self.specs.insert(spec.name.clone(), spec);
        Ok(())
    }

    pub fn names(&self) -> Vec<String> {
        self.specs.keys().cloned().collect()
    }

    pub fn specs(&self) -> impl Iterator<Item = &BackendSpec<B>> {
        self.specs.values()
    }

    pub fn resolve(&self, name: &str) -> Result<&BackendSpec<B>, RegistryError> {
        self.specs.get(name).ok_or_else(|| RegistryError::Unknown {
            family: self.family.clone(),
            name: name.to_owned(),
            known: self.names(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct StoreRegistries {
    pub core: Registry<CoreStoreBuilder>,
    pub claims: Registry<ClaimStoreBuilder>,
}

impl StoreRegistries {
    pub fn empty() -> Self {
        Self {
            core: Registry::new("store"),
            claims: Registry::new("claim store"),
        }
    }

    pub fn with_sqlite(core_sqlite_opener: SqliteCoreOpener) -> Self {
        let mut registries = Self::empty();
        let core_builder: CoreStoreBuilder = Arc::new(move |request: &BuildRequest<'_>| {
            (core_sqlite_opener)(&request.config.db_path, &request.config.project_id)
                .map_err(StoreConfigError::from)
        });
        let claim_builder: ClaimStoreBuilder = Arc::new(build_sqlite_claim_store);
        let _ = registries.core.register(BackendSpec::new(
            DEFAULT_BACKEND,
            "local SQLite file (default)",
            core_builder,
        ));
        let _ = registries.claims.register(BackendSpec::new(
            DEFAULT_BACKEND,
            "local SQLite file (default)",
            claim_builder,
        ));
        registries
    }
}

pub fn build_sqlite_claim_store(
    request: &BuildRequest<'_>,
) -> Result<Arc<dyn ClaimStore>, StoreConfigError> {
    let store =
        SqliteClaimStore::open_partition(&request.config.db_path, &request.config.project_id)?;
    Ok(Arc::new(store))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_name_lists_registered_choices() {
        let mut registry: Registry<u8> = Registry::new("store");
        registry
            .register(BackendSpec::new("sqlite", "s", 1))
            .unwrap();
        registry
            .register(BackendSpec::new("postgres", "p", 2))
            .unwrap();
        let err = registry.resolve("mysql").unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown store \"mysql\"; registered: \"postgres\", \"sqlite\""
        );
        assert_eq!(registry.names(), vec!["postgres", "sqlite"]);
    }

    #[test]
    fn empty_registry_says_none() {
        let registry: Registry<u8> = Registry::new("claim store");
        let err = registry.resolve("sqlite").unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown claim store \"sqlite\"; registered: (none)"
        );
    }

    #[test]
    fn duplicate_registration_is_refused() {
        let mut registry: Registry<u8> = Registry::new("store");
        registry
            .register(BackendSpec::new("sqlite", "s", 1))
            .unwrap();
        let err = registry
            .register(BackendSpec::new("sqlite", "again", 2))
            .unwrap_err();
        assert_eq!(
            err,
            RegistryError::Duplicate {
                family: "store".to_owned(),
                name: "sqlite".to_owned()
            }
        );
        assert_eq!(registry.resolve("sqlite").unwrap().build, 1);
    }

    #[test]
    fn with_sqlite_registers_sqlite_in_both_families() {
        let opener: SqliteCoreOpener = Arc::new(|_path: &Path, _partition: &str| {
            Err(StoreError::backend(std::io::Error::other(
                "not opened in this test",
            )))
        });
        let registries = StoreRegistries::with_sqlite(opener);
        assert_eq!(registries.core.names(), vec!["sqlite"]);
        assert_eq!(registries.claims.names(), vec!["sqlite"]);
        let spec = registries.claims.resolve("sqlite").unwrap();
        assert_eq!(spec.summary, "local SQLite file (default)");
    }

    #[test]
    fn a_later_postgres_entry_registers_without_touching_this_module() {
        let opener: SqliteCoreOpener = Arc::new(|_path: &Path, _partition: &str| {
            Err(StoreError::backend(std::io::Error::other("unused")))
        });
        let mut registries = StoreRegistries::with_sqlite(opener);
        let builder: ClaimStoreBuilder = Arc::new(|_request: &BuildRequest<'_>| {
            Err(StoreConfigError::MissingDsn {
                backend: "postgres".to_owned(),
            })
        });
        registries
            .claims
            .register(BackendSpec::new(
                "postgres",
                "durable Postgres backend",
                builder,
            ))
            .unwrap();
        assert_eq!(registries.claims.names(), vec!["postgres", "sqlite"]);
    }
}
