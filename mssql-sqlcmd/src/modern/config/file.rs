// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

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
        let path = if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            // Saving replaces the file, which would otherwise replace the link
            // and leave its target behind.
            fs::canonicalize(&path).map_err(|source| ConfigError::Io {
                path: path.clone(),
                source,
            })?
        } else {
            path
        };
        let io_error = |source| ConfigError::Io {
            path: path.clone(),
            source,
        };
        if !path.exists() {
            // Two commands can find the file missing together; only the first
            // may make it, or the second would wipe what the first saved.
            let _lock = lock(&path).map_err(io_error)?;
            if !path.exists() {
                write_private(&path, "").map_err(io_error)?;
            }
        }
        let config = read_config(&path)?;
        Ok(Self { path, config })
    }

    /// Applies `change` to what the file holds now and saves the result. Other
    /// sqlcmd processes wait their turn, so none of them loses its change to
    /// another's. When `change` or the save fails, nothing is saved and
    /// [`config`](Self::config) holds what the file did.
    pub fn update<T, E: From<ConfigError>>(
        &mut self,
        change: impl FnOnce(&mut SqlConfig) -> Result<T, E>,
    ) -> Result<T, E> {
        let _lock = lock(&self.path).map_err(|source| ConfigError::Io {
            path: self.path.clone(),
            source,
        })?;
        let loaded = read_config(&self.path)?;
        self.config = loaded.clone();
        let value = match change(&mut self.config) {
            Ok(value) => value,
            Err(error) => {
                self.config = loaded;
                return Err(error);
            }
        };
        if let Err(error) = self.save() {
            self.config = loaded;
            return Err(error.into());
        }
        Ok(value)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn config(&self) -> &SqlConfig {
        &self.config
    }

    /// For tests, which set up a file without the lock. Changes are made with
    /// [`update`](Self::update).
    #[cfg(test)]
    pub(crate) fn config_mut(&mut self) -> &mut SqlConfig {
        &mut self.config
    }

    /// Writes the file, readable by its owner only: it can hold passwords. It
    /// writes what this value holds, whatever the file holds now, so only
    /// [`update`](Self::update) is for changes: it takes the lock and reads
    /// first.
    pub(crate) fn save(&mut self) -> Result<(), ConfigError> {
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

fn read_config(path: &Path) -> Result<SqlConfig, ConfigError> {
    let text = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if text.trim().is_empty() {
        return Ok(SqlConfig::default());
    }
    serde_norway::from_str(&text).map_err(|source| ConfigError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Takes the lock that goes with the file, which is held until the returned
/// file is dropped.
fn lock(path: &Path) -> io::Result<fs::File> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_file_name(name))?;
    file.lock()?;
    Ok(file)
}

/// Writes `text` to a private file next to `path` and moves it into place, so
/// a write that fails leaves what `path` held whole.
fn write_private(path: &Path, text: &str) -> io::Result<()> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = path.with_file_name(name);
    write_via(&temporary, path, text)
}

/// Writes `text` to the new file `temporary` and moves it over `path`.
fn write_via(temporary: &Path, path: &Path, text: &str) -> io::Result<()> {
    // A name that is taken is not ours to remove: only what this call made is
    // cleaned up.
    let mut file = create_private(temporary)?;
    let written = (|| {
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok::<(), io::Error>(())
    })();
    drop(file);
    let written = written.and_then(|()| fs::rename(temporary, path));
    if written.is_err() {
        let _ = fs::remove_file(temporary);
    }
    written
}

#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// A new file only its owner and the system can open, whatever the folder it
/// is in lets others do.
#[cfg(windows)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};

    // A protected ACL that gives the owner and the system full access.
    let sddl: Vec<u16> = "D:P(A;;FA;;;OW)(A;;FA;;;SY)\0".encode_utf16().collect();
    let wide_path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();

    let mut descriptor = null_mut();
    // SAFETY: `sddl` is NUL-terminated, and `descriptor` is freed below.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    // SAFETY: `wide_path` is NUL-terminated and `attributes` outlives the call.
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    let opened = if handle == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: the handle is valid and nothing else owns it.
        Ok(unsafe { fs::File::from_raw_handle(handle) })
    };
    // SAFETY: `descriptor` came from the conversion above and is not used again.
    unsafe { LocalFree(descriptor) };
    opened
}

#[cfg(not(any(unix, windows)))]
fn create_private(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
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
            sql_address: "127.0.0.1",
            port: 1433,
            container_id: "abc123",
            runtime: None,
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

    #[test]
    fn updates_from_several_writers_all_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        ConfigFile::open(&path).unwrap();

        // Every writer holds the file as it was before any of the others wrote.
        let files: Vec<_> = (0..8u16)
            .map(|number| (number, ConfigFile::open(&path).unwrap()))
            .collect();
        let writers: Vec<_> = files
            .into_iter()
            .map(|(number, mut file)| {
                std::thread::spawn(move || {
                    let name = format!("context{number}");
                    file.update(|config| {
                        config.add_container_context(NewContainerContext {
                            context_name: &name,
                            port: 1433 + number,
                            ..context()
                        })
                    })
                    .unwrap();
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }

        let saved = ConfigFile::open(&path).unwrap();
        assert_eq!(saved.config().contexts.len(), 8);
        assert_eq!(saved.config().endpoints.len(), 8);
        assert_eq!(saved.config().users.len(), 8);
    }

    #[test]
    fn writers_that_find_the_file_missing_together_do_not_wipe_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let writers: Vec<_> = (0..8u16)
            .map(|number| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let mut file = ConfigFile::open(&path).unwrap();
                    let name = format!("context{number}");
                    file.update(|config| {
                        config.add_container_context(NewContainerContext {
                            context_name: &name,
                            port: 1433 + number,
                            ..context()
                        })
                    })
                    .unwrap();
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        assert_eq!(ConfigFile::open(&path).unwrap().config().contexts.len(), 8);
    }

    #[cfg(unix)]
    #[test]
    fn a_config_that_is_a_link_is_saved_through_to_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.yaml");
        let link = dir.path().join("link.yaml");
        fs::write(&target, "").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut file = ConfigFile::open(&link).unwrap();
        file.update(|config| config.add_container_context(context()))
            .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(fs::read_to_string(&target).unwrap().contains("mssql"));
    }

    #[test]
    fn a_temporary_name_that_is_taken_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let temporary = dir.path().join("sqlconfig.tmp");
        fs::write(&path, "kept").unwrap();
        fs::write(&temporary, "not ours").unwrap();

        assert!(write_via(&temporary, &path, "new").is_err());
        assert_eq!(fs::read_to_string(&temporary).unwrap(), "not ours");
        assert_eq!(fs::read_to_string(&path).unwrap(), "kept");
    }

    #[test]
    fn a_change_that_fails_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let mut file = ConfigFile::open(&path).unwrap();
        let error = file
            .update(|config| {
                config.add_container_context(NewContainerContext {
                    port: 0,
                    ..context()
                })
            })
            .unwrap_err();
        assert!(matches!(error, ConfigError::MissingValue(_)), "{error}");
        assert_eq!(
            *ConfigFile::open(&path).unwrap().config(),
            SqlConfig::default()
        );
    }

    #[test]
    fn a_change_that_mutates_and_then_fails_leaves_the_loaded_config_in_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let mut file = ConfigFile::open(&path).unwrap();
        file.update(|config| config.add_container_context(context()))
            .unwrap();
        let saved = file.config().clone();
        let error = file
            .update(|config| {
                config.contexts.clear();
                config.current_context = "gone".to_string();
                Err::<(), _>(ConfigError::MissingValue("test"))
            })
            .unwrap_err();
        assert!(matches!(error, ConfigError::MissingValue(_)), "{error}");
        assert_eq!(*file.config(), saved);
    }

    #[test]
    fn a_save_that_fails_leaves_the_loaded_config_in_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let mut file = ConfigFile::open(&path).unwrap();
        let before = file.config().clone();
        let in_the_way = path.clone();
        let error = file
            .update(|config| {
                // Nothing can be moved over a folder, so the save fails.
                fs::remove_file(&in_the_way).unwrap();
                fs::create_dir(&in_the_way).unwrap();
                config.add_container_context(context())
            })
            .unwrap_err();
        assert!(matches!(error, ConfigError::Io { .. }), "{error}");
        assert_eq!(*file.config(), before);
    }

    #[test]
    fn a_save_that_fails_leaves_no_partial_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sqlconfig");
        let mut file = ConfigFile::open(&path).unwrap();
        // Nothing can be moved over a folder.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(file.save().is_err());
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[cfg(windows)]
    #[test]
    fn saving_leaves_the_file_to_its_owner_and_the_system() {
        let dir = tempfile::tempdir().unwrap();
        for existing in [false, true] {
            let path = dir.path().join(format!("sqlconfig{existing}"));
            if existing {
                fs::write(&path, "").unwrap();
            }
            let mut file = ConfigFile::open(&path).unwrap();
            file.save().unwrap();

            // The access control list as SDDL, whose trustee codes (`SY` for
            // the system, `BA` for the administrators) are the same on every
            // language of Windows, unlike the names `icacls` prints.
            let saved = dir.path().join(format!("acl{existing}.txt"));
            let status = std::process::Command::new("icacls")
                .arg(&path)
                .arg("/save")
                .arg(&saved)
                .output()
                .unwrap()
                .status;
            assert!(status.success());
            let bytes = fs::read(&saved).unwrap();
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            let sddl = String::from_utf16_lossy(&units);
            for (trustee, group) in [
                ("WD", "everyone"),
                ("BU", "users"),
                ("AU", "authenticated users"),
            ] {
                assert!(
                    !sddl.contains(&format!(";;;{trustee})")),
                    "{group} can open the file:\n{sddl}"
                );
            }
            assert!(sddl.contains(";;;SY)"), "{sddl}");
            // Inherited access would have added the administrators.
            assert!(!sddl.contains(";;;BA)"), "{sddl}");
        }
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
