// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::error::ConfigError;
use super::model::SqlConfig;

const CURRENT_VERSION: &str = "v1";

/// The sqlconfig file and what it held when it was opened.
#[derive(Debug)]
pub struct ConfigFile {
    path: PathBuf,
    config: SqlConfig,
}

impl ConfigFile {
    /// `.sqlcmd/sqlconfig` in the user's home directory, or in the current
    /// directory when the home directory is not known.
    pub fn default_path() -> PathBuf {
        std::env::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".sqlcmd")
            .join("sqlconfig")
    }

    /// Opens the file, creating it and its folder when they are missing.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, ConfigError> {
        let path = path.into();
        if let Some(extension) = path.extension().and_then(|extension| extension.to_str())
            && !extension.eq_ignore_ascii_case("yaml")
            && !extension.eq_ignore_ascii_case("yml")
        {
            return Err(ConfigError::UnsupportedExtension {
                extension: extension.to_string(),
                path,
            });
        }
        let io_error = |source| ConfigError::Io {
            path: path.clone(),
            source,
        };
        if let Some(folder) = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            fs::create_dir_all(folder).map_err(io_error)?;
        }
        if !path.exists() {
            write_private(&path, "").map_err(io_error)?;
        }
        let text = fs::read_to_string(&path).map_err(io_error)?;
        let config = if text.trim().is_empty() {
            SqlConfig::default()
        } else {
            serde_norway::from_str(&text).map_err(|source| ConfigError::Parse {
                path: path.clone(),
                source,
            })?
        };
        Ok(Self { path, config })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &SqlConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut SqlConfig {
        &mut self.config
    }

    /// Writes the file, readable by its owner only: it can hold passwords.
    pub fn save(&mut self) -> Result<(), ConfigError> {
        if self.config.version.is_empty() {
            self.config.version = CURRENT_VERSION.to_string();
        }
        let text = serde_norway::to_string(&self.config).map_err(|source| ConfigError::Parse {
            path: self.path.clone(),
            source,
        })?;
        write_private(&self.path, &text).map_err(|source| ConfigError::Io {
            path: self.path.clone(),
            source,
        })
    }
}

fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modern::config::contexts::NewContainerContext;
    use crate::modern::secret::PasswordEncryption;

    fn context() -> NewContainerContext<'static> {
        NewContainerContext {
            context_name: "mssql",
            image: "mcr.microsoft.com/mssql/server:latest",
            port: 1433,
            container_id: "abc123",
            username: "alice",
            password: "p@ss",
            password_encryption: PasswordEncryption::None,
        }
    }

    #[test]
    fn opening_a_missing_file_creates_it_and_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".sqlcmd").join("sqlconfig");
        let file = ConfigFile::open(&path).unwrap();
        assert!(path.exists());
        assert_eq!(*file.config(), SqlConfig::default());
    }

    #[test]
    fn what_is_saved_is_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let mut file = ConfigFile::open(&path).unwrap();
        file.config_mut().add_container_context(context()).unwrap();
        file.save().unwrap();

        let reopened = ConfigFile::open(&path).unwrap();
        assert_eq!(reopened.config().version, "v1");
        assert_eq!(reopened.config().current_context, "mssql");
        assert_eq!(reopened.config(), file.config());
    }

    #[test]
    fn a_file_with_a_yaml_extension_is_accepted_and_another_is_not() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ConfigFile::open(dir.path().join("config.YML")).is_ok());
        let error = ConfigFile::open(dir.path().join("config.json")).unwrap_err();
        assert!(
            matches!(error, ConfigError::UnsupportedExtension { .. }),
            "{error}"
        );
    }

    #[test]
    fn a_file_that_is_not_yaml_for_a_config_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        fs::write(&path, "endpoints: [unclosed").unwrap();
        let error = ConfigFile::open(&path).unwrap_err();
        assert!(matches!(error, ConfigError::Parse { .. }), "{error}");
        assert!(error.to_string().contains("sqlconfig"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn saving_makes_the_file_private_even_when_it_was_not() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        let mut file = ConfigFile::open(&path).unwrap();
        file.save().unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
