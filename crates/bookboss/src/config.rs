use std::path::PathBuf;

use bb_api::ApiConfig;
use bb_database::DatabaseConfig;
use bb_frontend::{FrontendConfig, OidcConfig};
use bb_metadata::MetadataConfig;
use serde::{Deserialize, de::DeserializeOwned};

use crate::error::Error;

#[derive(Debug, Deserialize)]
pub struct ImportConfig {
    pub bookdrop_path: PathBuf,
    #[serde(default = "ImportConfig::default_scan_interval")]
    pub scan_interval_secs: u64,
    #[serde(default = "ImportConfig::default_worker_poll_interval")]
    pub worker_poll_interval_secs: u64,
}

impl ImportConfig {
    fn default_scan_interval() -> u64 {
        60
    }

    fn default_worker_poll_interval() -> u64 {
        5
    }
}

#[derive(Debug, Deserialize)]
pub struct LibraryConfig {
    pub library_path: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub api: ApiConfig,
    pub database: DatabaseConfig,
    pub encryption_secret: String,
    #[serde(default)]
    pub frontend: FrontendConfig,
    pub import: ImportConfig,
    pub library: LibraryConfig,
    #[serde(default)]
    pub metadata: MetadataConfig,
    #[serde(default)]
    pub oidc: OidcConfig,
}

impl Config {
    pub fn load() -> Result<Self, Error> {
        deserialize_env(config::Environment::default())
    }
}

/// Deserializes `T` from the `BOOKBOSS__` settings in `source`.
fn deserialize_env<T: DeserializeOwned>(source: config::Environment) -> Result<T, Error> {
    let config = config::Config::builder()
        .add_source(source.prefix("BOOKBOSS").try_parsing(true).separator("__"))
        .build()?;

    let config = config.try_deserialize()?;

    Ok(config)
}

/// Loads only the metadata section, so client commands don't need the server
/// settings.
pub fn load_metadata() -> Result<MetadataConfig, Error> {
    load_metadata_from(config::Environment::default())
}

fn load_metadata_from(source: config::Environment) -> Result<MetadataConfig, Error> {
    #[derive(Deserialize)]
    struct MetadataOnly {
        #[serde(default)]
        metadata: MetadataConfig,
    }

    Ok(deserialize_env::<MetadataOnly>(source)?.metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED: [(&str, &str); 4] = [
        ("BOOKBOSS__DATABASE__DATABASE_URL", "sqlite::memory:"),
        ("BOOKBOSS__ENCRYPTION_SECRET", "test-secret"),
        ("BOOKBOSS__IMPORT__BOOKDROP_PATH", "/tmp/bookdrop"),
        ("BOOKBOSS__LIBRARY__LIBRARY_PATH", "/tmp/library"),
    ];

    const TOKEN: (&str, &str) = ("BOOKBOSS__METADATA__HARDCOVER_API_TOKEN", "test-token");

    fn settings(pairs: &[(&str, &str)]) -> config::Environment {
        let map = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        config::Environment::default().source(Some(map))
    }

    #[test]
    fn metadata_loads_token_without_server_settings() {
        let metadata = load_metadata_from(settings(&[TOKEN])).unwrap();

        assert_eq!(metadata.hardcover_api_token.as_deref(), Some("test-token"));
    }

    #[test]
    fn metadata_loads_without_any_settings() {
        let metadata = load_metadata_from(settings(&[])).unwrap();

        assert_eq!(metadata.hardcover_api_token, None);
    }

    #[test]
    fn full_config_requires_each_server_setting() {
        deserialize_env::<Config>(settings(&[])).unwrap_err();

        for (missing, _) in REQUIRED {
            let pairs: Vec<_> = REQUIRED.into_iter().filter(|(key, _)| *key != missing).collect();

            assert!(deserialize_env::<Config>(settings(&pairs)).is_err(), "loaded without {missing}");
        }
    }

    #[test]
    fn full_config_loads_with_server_settings() {
        let config = deserialize_env::<Config>(settings(&REQUIRED)).unwrap();

        assert_eq!(config.encryption_secret, "test-secret");
        assert_eq!(config.library.library_path, PathBuf::from("/tmp/library"));
    }
}
