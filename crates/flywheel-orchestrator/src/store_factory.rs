use std::sync::Arc;

use flywheel_core::store::{HarnessStore, StoreError};

use crate::claims::{ClaimStore, ClaimStoreError};
use crate::store_registry::{BuildRequest, Environ, RegistryError, StoreRegistries};

pub use crate::store_registry::{
    DEFAULT_BACKEND, DEFAULT_PARTITION, SqliteCoreOpener, StoreConfig, environ_from_process,
};

pub const PG_DSN_ENV: &str = "FLYWHEEL_PG_DSN";
pub const PG_DSN_FALLBACK_ENV: &str = "DATABASE_URL";

#[derive(Debug, thiserror::Error)]
pub enum StoreConfigError {
    #[error(transparent)]
    UnknownBackend(#[from] RegistryError),
    #[error(
        "store backend is {backend} but neither {PG_DSN_ENV} nor {PG_DSN_FALLBACK_ENV} is set; \
         export one with a {backend} connection string"
    )]
    MissingDsn { backend: String },
    #[error(
        "store backend is {backend} but the database is unreachable; checked {PG_DSN_ENV} then \
         {PG_DSN_FALLBACK_ENV} for the DSN"
    )]
    Unreachable {
        backend: String,
        #[source]
        source: Box<dyn std::error::Error + Send + Sync + 'static>,
    },
    #[error(transparent)]
    Core(#[from] StoreError),
    #[error(transparent)]
    Claims(#[from] ClaimStoreError),
}

pub fn resolve_postgres_dsn(environ: &Environ) -> Option<String> {
    [PG_DSN_ENV, PG_DSN_FALLBACK_ENV]
        .into_iter()
        .filter_map(|name| environ.get(name))
        .find(|value| !value.trim().is_empty())
        .cloned()
}

#[derive(Clone)]
pub struct StoreBundle {
    pub core: Arc<dyn HarnessStore>,
    pub claims: Arc<dyn ClaimStore>,
}

impl std::fmt::Debug for StoreBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreBundle").finish_non_exhaustive()
    }
}

pub fn build_store(
    registries: &StoreRegistries,
    config: &StoreConfig,
    environ: &Environ,
) -> Result<Arc<dyn HarnessStore>, StoreConfigError> {
    let spec = registries.core.resolve(&config.backend)?;
    (spec.build)(&BuildRequest { config, environ })
}

pub fn build_claim_store(
    registries: &StoreRegistries,
    config: &StoreConfig,
    environ: &Environ,
) -> Result<Arc<dyn ClaimStore>, StoreConfigError> {
    let spec = registries.claims.resolve(&config.backend)?;
    (spec.build)(&BuildRequest { config, environ })
}

pub fn open_stores(
    registries: &StoreRegistries,
    config: &StoreConfig,
    environ: &Environ,
) -> Result<StoreBundle, StoreConfigError> {
    Ok(StoreBundle {
        core: build_store(registries, config, environ)?,
        claims: build_claim_store(registries, config, environ)?,
    })
}

pub fn preflight_store(
    registries: &StoreRegistries,
    config: &StoreConfig,
    environ: &Environ,
) -> Result<(), StoreConfigError> {
    if config.backend == DEFAULT_BACKEND {
        return Ok(());
    }
    match build_store(registries, config, environ) {
        Ok(store) => {
            drop(store);
            Ok(())
        }
        Err(err @ StoreConfigError::UnknownBackend(_))
        | Err(err @ StoreConfigError::MissingDsn { .. })
        | Err(err @ StoreConfigError::Unreachable { .. }) => Err(err),
        Err(StoreConfigError::Core(source)) => Err(StoreConfigError::Unreachable {
            backend: config.backend.clone(),
            source: Box::new(source),
        }),
        Err(StoreConfigError::Claims(source)) => Err(StoreConfigError::Unreachable {
            backend: config.backend.clone(),
            source: Box::new(source),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_registry::{BackendSpec, CoreStoreBuilder};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Mutex;

    fn env(pairs: &[(&str, &str)]) -> Environ {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn resolve_dsn_primary_wins_silently() {
        let environ = env(&[
            (PG_DSN_ENV, "postgresql://primary"),
            (PG_DSN_FALLBACK_ENV, "postgresql://fallback"),
        ]);
        assert_eq!(
            resolve_postgres_dsn(&environ).as_deref(),
            Some("postgresql://primary")
        );
    }

    #[test]
    fn resolve_dsn_falls_back_to_database_url() {
        let environ = env(&[(PG_DSN_FALLBACK_ENV, "postgresql://fallback")]);
        assert_eq!(
            resolve_postgres_dsn(&environ).as_deref(),
            Some("postgresql://fallback")
        );
    }

    #[test]
    fn resolve_dsn_none_when_unset_and_whitespace_is_unset() {
        assert_eq!(resolve_postgres_dsn(&Environ::new()), None);
        let environ = env(&[(PG_DSN_ENV, "   "), (PG_DSN_FALLBACK_ENV, "")]);
        assert_eq!(resolve_postgres_dsn(&environ), None);
        let environ = env(&[(PG_DSN_ENV, ""), (PG_DSN_FALLBACK_ENV, "postgresql://x")]);
        assert_eq!(
            resolve_postgres_dsn(&environ).as_deref(),
            Some("postgresql://x")
        );
    }

    fn recording_registries(
        seen: Arc<Mutex<Vec<(std::path::PathBuf, String)>>>,
    ) -> StoreRegistries {
        let opener: SqliteCoreOpener = Arc::new(move |path: &Path, partition: &str| {
            seen.lock()
                .unwrap()
                .push((path.to_path_buf(), partition.to_owned()));
            Err(StoreError::backend(std::io::Error::other(
                "core store opener stub for the factory tests",
            )))
        });
        StoreRegistries::with_sqlite(opener)
    }

    #[test]
    fn sqlite_config_opens_claim_store_at_path_and_ignores_dsn_env() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("flywheel.db");
        let registries = recording_registries(Arc::new(Mutex::new(Vec::new())));
        let environ = env(&[(PG_DSN_ENV, "postgresql://ignored")]);
        let config = StoreConfig::sqlite(&db_path);
        let claims = build_claim_store(&registries, &config, &environ).unwrap();
        assert!(db_path.exists());
        let claim = claims
            .acquire_claim(
                "task-a",
                "worker-1",
                chrono::Utc::now(),
                30.0,
                &BTreeSet::new(),
            )
            .unwrap();
        assert!(claim.is_some());
    }

    #[test]
    fn build_store_routes_db_path_and_partition_to_the_core_opener() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let registries = recording_registries(seen.clone());
        let config = StoreConfig::sqlite("/tmp/some.db").with_project_id("proj-1");
        let Err(err) = build_store(&registries, &config, &Environ::new()) else {
            panic!("the recording opener always fails");
        };
        assert!(matches!(err, StoreConfigError::Core(_)), "{err}");
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[(
                std::path::PathBuf::from("/tmp/some.db"),
                "proj-1".to_owned()
            )]
        );
        assert_eq!(StoreConfig::sqlite("/tmp/x").project_id, DEFAULT_PARTITION);
    }

    #[test]
    fn unknown_backend_fails_through_the_registry() {
        let registries = recording_registries(Arc::new(Mutex::new(Vec::new())));
        let config = StoreConfig {
            backend: "mysql".to_owned(),
            db_path: "/tmp/x.db".into(),
            schema: None,
            dsn: None,
            project_id: DEFAULT_PARTITION.to_owned(),
        };
        let Err(err) = build_claim_store(&registries, &config, &Environ::new()) else {
            panic!("mysql is not registered");
        };
        assert_eq!(
            err.to_string(),
            "unknown claim store \"mysql\"; registered: \"sqlite\""
        );
    }

    #[test]
    fn preflight_is_a_noop_for_sqlite_and_creates_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("never.db");
        let registries = recording_registries(Arc::new(Mutex::new(Vec::new())));
        preflight_store(&registries, &StoreConfig::sqlite(&db_path), &Environ::new()).unwrap();
        assert!(!db_path.exists());
    }

    #[test]
    fn preflight_surfaces_missing_dsn_and_wraps_connection_failures() {
        let mut registries = recording_registries(Arc::new(Mutex::new(Vec::new())));
        let builder: CoreStoreBuilder =
            Arc::new(
                |request: &BuildRequest<'_>| match resolve_postgres_dsn(request.environ) {
                    None => Err(StoreConfigError::MissingDsn {
                        backend: "postgres".to_owned(),
                    }),
                    Some(dsn) => Err(StoreConfigError::Core(StoreError::backend(
                        std::io::Error::other(format!("connection refused for {dsn}")),
                    ))),
                },
            );
        registries
            .core
            .register(BackendSpec::new(
                "postgres",
                "durable Postgres backend",
                builder,
            ))
            .unwrap();
        let config = StoreConfig {
            backend: "postgres".to_owned(),
            db_path: "/tmp/unused.db".into(),
            schema: Some("flywheel".to_owned()),
            dsn: None,
            project_id: DEFAULT_PARTITION.to_owned(),
        };

        let missing = preflight_store(&registries, &config, &Environ::new()).unwrap_err();
        let message = missing.to_string();
        assert!(message.contains(PG_DSN_ENV) && message.contains(PG_DSN_FALLBACK_ENV));
        assert!(message.starts_with("store backend is postgres"));

        let secret = "postgresql://user:hunter2@db.example/flywheel";
        let environ = env(&[(PG_DSN_FALLBACK_ENV, secret)]);
        let unreachable = preflight_store(&registries, &config, &environ).unwrap_err();
        assert!(matches!(unreachable, StoreConfigError::Unreachable { .. }));
        assert!(!unreachable.to_string().contains("hunter2"));
        assert!(unreachable.to_string().contains("unreachable"));
    }

    #[test]
    fn open_stores_builds_the_core_store_first_and_surfaces_its_failure() {
        let registries = recording_registries(Arc::new(Mutex::new(Vec::new())));
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("bundle.db");
        let config = StoreConfig::sqlite(&db_path);
        let Err(err) = open_stores(&registries, &config, &Environ::new()) else {
            panic!("the recording opener always fails");
        };
        assert!(matches!(err, StoreConfigError::Core(_)), "{err}");
        assert!(!db_path.exists());
    }
}
