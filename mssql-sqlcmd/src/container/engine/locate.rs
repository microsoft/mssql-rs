// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Where an engine can be found on this computer, without asking the user.
//!
//! Two places say where the user's own tools look: the `DOCKER_HOST`
//! environment variable and the current Docker context, which Docker Desktop
//! and `docker context create` write. Failing both, the usual places are the
//! addresses engines listen on by default.
//!
//! Everything is read through [`Host`], so the lookup can be tested against a
//! machine that exists only in the test.

use std::path::{Path, PathBuf};

use super::endpoint::Endpoint;
use super::transport::{SystemTransport, Transport};

/// The operating system, as far as where engines listen depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostOs {
    Windows,
    MacOs,
    Linux,
    Other,
}

/// The computer the lookup runs on.
pub trait Host {
    fn os(&self) -> HostOs;
    fn var(&self, name: &str) -> Option<String>;
    fn read(&self, path: &Path) -> Option<String>;
    fn subfolders(&self, path: &Path) -> Vec<PathBuf>;
    /// The entries of `path` that are not folders, such as sockets.
    fn files(&self, path: &Path) -> Vec<PathBuf>;
    fn exists(&self, path: &Path) -> bool;
    /// `path` with the links in it followed, so that every way of reaching
    /// one socket gives the same path. A path that cannot be followed is its
    /// own.
    fn resolve(&self, path: &Path) -> PathBuf;
    /// A way to connect to `endpoint`.
    fn transport(&self, endpoint: &Endpoint) -> Box<dyn Transport>;
}

/// This computer.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemHost;

impl Host for SystemHost {
    fn os(&self) -> HostOs {
        if cfg!(windows) {
            HostOs::Windows
        } else if cfg!(target_os = "macos") {
            HostOs::MacOs
        } else if cfg!(target_os = "linux") {
            HostOs::Linux
        } else {
            HostOs::Other
        }
    }

    fn var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }

    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn subfolders(&self, path: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect()
    }

    fn files(&self, path: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| !path.is_dir())
            .collect()
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn transport(&self, endpoint: &Endpoint) -> Box<dyn Transport> {
        Box::new(SystemTransport::new(endpoint.clone()))
    }
}

/// What the user's settings name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Configured {
    /// Which setting says so, for messages: `DOCKER_HOST`.
    pub source: String,
    /// Where it points, or why it points nowhere.
    pub endpoint: Result<Endpoint, String>,
}

/// The engine the user's own settings point Docker's tools at, if any.
/// `DOCKER_HOST` wins over a context, as it does for the `docker` command.
pub fn configured(host: &dyn Host) -> Option<Configured> {
    if let Some(address) = host
        .var("DOCKER_HOST")
        .filter(|value| !value.trim().is_empty())
    {
        return Some(Configured {
            source: "DOCKER_HOST".to_string(),
            endpoint: Endpoint::parse(&address)
                .map_err(|error| format!("DOCKER_HOST is `{address}`, and {error}")),
        });
    }
    if host
        .var("DOCKER_CONTEXT")
        .is_some_and(|value| value.trim() == "default")
    {
        // The default context is Docker's own address. The user asked for it
        // by name, so an engine that is not there is not replaced by another.
        let endpoint = match host.os() {
            HostOs::Windows => Endpoint::NamedPipe("docker_engine".to_string()),
            _ => Endpoint::Unix(PathBuf::from("/var/run/docker.sock")),
        };
        return Some(Configured {
            source: "DOCKER_CONTEXT".to_string(),
            endpoint: Ok(endpoint),
        });
    }
    let explicit = host
        .var("DOCKER_CONTEXT")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(config) = docker_config_folder(host) else {
        // An explicit context is the user's choice even when its store cannot
        // be located, so it is a configured engine that is not there rather
        // than no setting at all.
        return explicit.map(|context| Configured {
            source: format!("the Docker context {context}"),
            endpoint: Err(format!(
                "the Docker context {context} cannot be looked up, as none of DOCKER_CONFIG, \
                 HOME and USERPROFILE says where Docker's settings are"
            )),
        });
    };
    let context = explicit
        .or_else(|| current_context(host, &config))
        .filter(|name| name != "default")?;
    Some(Configured {
        source: format!("the Docker context {context}"),
        endpoint: context_endpoint(host, &config, &context),
    })
}

fn docker_config_folder(host: &dyn Host) -> Option<PathBuf> {
    if let Some(folder) = host.var("DOCKER_CONFIG").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(folder));
    }
    let home = host
        .var(if host.os() == HostOs::Windows {
            "USERPROFILE"
        } else {
            "HOME"
        })
        .filter(|value| !value.is_empty())?;
    Some(Path::new(&home).join(".docker"))
}

/// `currentContext` of the Docker CLI's config file.
fn current_context(host: &dyn Host, config: &Path) -> Option<String> {
    let text = host.read(&config.join("config.json"))?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json.get("currentContext")?
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// The Docker endpoint of the context called `name`. The store keeps each
/// context in a folder named for a hash of its name, so the folders are read
/// for the name instead of the hash being worked out.
fn context_endpoint(host: &dyn Host, config: &Path, name: &str) -> Result<Endpoint, String> {
    let store = config.join("contexts").join("meta");
    for folder in host.subfolders(&store) {
        let Some(text) = host.read(&folder.join("meta.json")) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if meta.get("Name").and_then(|value| value.as_str()) != Some(name) {
            continue;
        }
        let address = meta
            .pointer("/Endpoints/docker/Host")
            .and_then(|value| value.as_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("the Docker context {name} has no Docker endpoint"))?;
        return Endpoint::parse(address)
            .map_err(|error| format!("the Docker context {name} is `{address}`, and {error}"));
    }
    Err(format!(
        "the Docker context {name} is not in {}",
        store.display()
    ))
}

/// The addresses engines listen on by default, on this operating system. On
/// Windows they are pipes, whose existence is not looked up, as looking would
/// connect to them; elsewhere they are sockets that exist.
pub fn well_known(host: &dyn Host) -> Vec<Endpoint> {
    let home = host
        .var(if host.os() == HostOs::Windows {
            "USERPROFILE"
        } else {
            "HOME"
        })
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let runtime_folder = host
        .var("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let under = |base: &Option<PathBuf>, rest: &str| base.as_ref().map(|base| base.join(rest));

    let sockets: Vec<Option<PathBuf>> = match host.os() {
        HostOs::Windows => {
            return [
                "dockerDesktopLinuxEngine",
                "docker_engine",
                "podman-machine-default",
            ]
            .into_iter()
            .map(|name| Endpoint::NamedPipe(name.to_string()))
            .collect();
        }
        HostOs::Linux => vec![
            Some(PathBuf::from("/var/run/docker.sock")),
            // Docker without root, and Podman with and without it.
            under(&runtime_folder, "docker.sock"),
            under(&runtime_folder, "podman/podman.sock"),
            Some(PathBuf::from("/run/podman/podman.sock")),
            under(&home, ".docker/desktop/docker.sock"),
        ],
        HostOs::MacOs => {
            let mut sockets = vec![
                under(&home, ".docker/run/docker.sock"),
                Some(PathBuf::from("/var/run/docker.sock")),
            ];
            sockets.extend(podman_machine_sockets(host).into_iter().map(Some));
            // Where Podman Desktop's documentation says a Podman machine's
            // API socket is.
            sockets.push(under(
                &home,
                ".local/share/containers/podman/machine/podman.sock",
            ));
            sockets
        }
        HostOs::Other => vec![Some(PathBuf::from("/var/run/docker.sock"))],
    };
    sockets
        .into_iter()
        .flatten()
        .filter(|path| host.exists(path))
        .map(Endpoint::Unix)
        .collect()
}

/// The API sockets of the Podman machines on macOS. Podman puts each one in
/// `$TMPDIR/podman` (`/tmp/podman` when `TMPDIR` is not set) and names it
/// `<machine>-api.sock`, so every machine is found, whatever it is called.
/// The default machine's is first, and the others follow by name.
fn podman_machine_sockets(host: &dyn Host) -> Vec<PathBuf> {
    const DEFAULT_MACHINE: &str = "podman-machine-default-api.sock";
    let temporary = host
        .var("TMPDIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    let mut sockets: Vec<PathBuf> = host
        .files(&temporary.join("podman"))
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.len() > "-api.sock".len() && name.ends_with("-api.sock"))
        })
        .collect();
    sockets.sort_by_key(|path| {
        (
            path.file_name().is_none_or(|name| name != DEFAULT_MACHINE),
            path.clone(),
        )
    });
    sockets
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::RefCell;
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::container::engine::testing::{Script, ScriptedTransport};

    /// A computer made of what a test puts on it.
    pub(crate) struct FakeHost {
        pub os: HostOs,
        pub vars: HashMap<String, String>,
        pub files: HashMap<PathBuf, String>,
        pub existing: HashSet<PathBuf>,
        /// Paths that are links, and where they lead.
        pub links: HashMap<PathBuf, PathBuf>,
        /// What each address answers: the scripts of the connections made to it.
        pub engines: RefCell<HashMap<String, ScriptedTransport>>,
    }

    impl FakeHost {
        pub(crate) fn new(os: HostOs) -> Self {
            Self {
                os,
                vars: HashMap::new(),
                files: HashMap::new(),
                existing: HashSet::new(),
                links: HashMap::new(),
                engines: RefCell::default(),
            }
        }

        pub(crate) fn var(mut self, name: &str, value: &str) -> Self {
            self.vars.insert(name.to_string(), value.to_string());
            self
        }

        pub(crate) fn file(mut self, path: &str, text: &str) -> Self {
            self.files.insert(PathBuf::from(path), text.to_string());
            self
        }

        pub(crate) fn socket(mut self, path: &str) -> Self {
            self.existing.insert(PathBuf::from(path));
            self
        }

        /// `path` is a link to `target`.
        pub(crate) fn link(mut self, path: &str, target: &str) -> Self {
            self.links
                .insert(PathBuf::from(path), PathBuf::from(target));
            self
        }

        /// An engine at `address` that answers `scripts`, one for a connection.
        pub(crate) fn engine(self, address: &str, scripts: Vec<Script>) -> Self {
            self.engines.borrow_mut().insert(
                Self::key(&Endpoint::parse(address).unwrap()),
                ScriptedTransport::new(scripts),
            );
            self
        }

        /// What an address is called, whatever case and separators it was
        /// written with.
        fn key(endpoint: &Endpoint) -> String {
            endpoint.identity().replace('\\', "/").to_lowercase()
        }
    }

    impl Host for FakeHost {
        fn os(&self) -> HostOs {
            self.os
        }

        fn var(&self, name: &str) -> Option<String> {
            self.vars.get(name).cloned()
        }

        fn read(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn subfolders(&self, path: &Path) -> Vec<PathBuf> {
            let mut folders: Vec<PathBuf> = self
                .files
                .keys()
                .filter_map(|file| file.parent())
                .filter(|folder| folder.parent() == Some(path))
                .map(Path::to_path_buf)
                .collect();
            folders.sort();
            folders.dedup();
            folders
        }

        fn files(&self, path: &Path) -> Vec<PathBuf> {
            let mut files: Vec<PathBuf> = self
                .existing
                .iter()
                .filter(|file| file.parent() == Some(path))
                .cloned()
                .collect();
            files.sort();
            files
        }

        fn exists(&self, path: &Path) -> bool {
            self.existing.contains(path)
        }

        fn resolve(&self, path: &Path) -> PathBuf {
            self.links
                .get(path)
                .cloned()
                .unwrap_or_else(|| path.to_path_buf())
        }

        fn transport(&self, endpoint: &Endpoint) -> Box<dyn Transport> {
            // Every transport to an address shares the connections it has left.
            let transport = match self.engines.borrow().get(&Self::key(endpoint)) {
                Some(transport) => transport.clone(),
                None => ScriptedTransport::refusing(),
            };
            Box::new(transport.described(endpoint.to_string()))
        }
    }

    fn meta(name: &str, host: &str) -> String {
        format!(r#"{{"Name":"{name}","Endpoints":{{"docker":{{"Host":"{host}"}}}}}}"#)
    }

    const DESKTOP_CONTEXT: &str = "/h/.docker/contexts/meta/fe9c6bd7/meta.json";

    #[test]
    fn docker_host_is_what_the_user_set() {
        let host = FakeHost::new(HostOs::Linux).var("DOCKER_HOST", "unix:///custom.sock");
        assert_eq!(
            configured(&host),
            Some(Configured {
                source: "DOCKER_HOST".into(),
                endpoint: Ok(Endpoint::Unix("/custom.sock".into())),
            })
        );
    }

    #[test]
    fn a_docker_host_that_is_not_an_address_is_reported_not_skipped() {
        let host = FakeHost::new(HostOs::Linux).var("DOCKER_HOST", "ssh://me@elsewhere");
        let configured = configured(&host).unwrap();
        assert_eq!(configured.source, "DOCKER_HOST");
        assert!(configured.endpoint.unwrap_err().contains("ssh"));
    }

    #[test]
    fn docker_host_wins_over_a_context() {
        let host = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .var("DOCKER_HOST", "unix:///a.sock")
            .var("DOCKER_CONTEXT", "desktop-linux");
        assert_eq!(configured(&host).unwrap().source, "DOCKER_HOST");
    }

    #[test]
    fn the_current_context_names_the_engine() {
        let host = FakeHost::new(HostOs::Windows)
            .var("USERPROFILE", "/h")
            .file(
                "/h/.docker/config.json",
                r#"{"currentContext":"desktop-linux"}"#,
            )
            .file(
                DESKTOP_CONTEXT,
                &meta("desktop-linux", "npipe:////./pipe/dockerDesktopLinuxEngine"),
            )
            .file(
                "/h/.docker/contexts/meta/00000001/meta.json",
                &meta("other", "unix:///other.sock"),
            );
        assert_eq!(
            configured(&host),
            Some(Configured {
                source: "the Docker context desktop-linux".into(),
                endpoint: Ok(Endpoint::NamedPipe("dockerDesktopLinuxEngine".into())),
            })
        );
    }

    #[test]
    fn docker_context_in_the_environment_beats_the_config_file() {
        let host = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .var("DOCKER_CONTEXT", "podman")
            .file(
                "/h/.docker/config.json",
                r#"{"currentContext":"desktop-linux"}"#,
            )
            .file(DESKTOP_CONTEXT, &meta("desktop-linux", "unix:///d.sock"))
            .file(
                "/h/.docker/contexts/meta/aa/meta.json",
                &meta("podman", "unix:///p.sock"),
            );
        assert_eq!(
            configured(&host).unwrap().endpoint,
            Ok(Endpoint::Unix("/p.sock".into()))
        );
    }

    #[test]
    fn docker_config_moves_the_folder() {
        let host = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .var("DOCKER_CONFIG", "/etc/dk")
            .file("/etc/dk/config.json", r#"{"currentContext":"x"}"#)
            .file(
                "/etc/dk/contexts/meta/1/meta.json",
                &meta("x", "unix:///x.sock"),
            );
        assert_eq!(
            configured(&host).unwrap().endpoint,
            Ok(Endpoint::Unix("/x.sock".into()))
        );
    }

    #[test]
    fn an_explicit_default_context_is_dockers_own_address_and_not_nothing() {
        let linux = FakeHost::new(HostOs::Linux).var("DOCKER_CONTEXT", "default");
        assert_eq!(
            configured(&linux),
            Some(Configured {
                source: "DOCKER_CONTEXT".to_string(),
                endpoint: Ok(Endpoint::Unix("/var/run/docker.sock".into())),
            })
        );
        let windows = FakeHost::new(HostOs::Windows).var("DOCKER_CONTEXT", "default");
        assert_eq!(
            configured(&windows).unwrap().endpoint,
            Ok(Endpoint::NamedPipe("docker_engine".into()))
        );
        // DOCKER_HOST still wins over it.
        let both = linux.var("DOCKER_HOST", "unix:///other.sock");
        assert_eq!(
            configured(&both).unwrap().endpoint,
            Ok(Endpoint::Unix("/other.sock".into()))
        );
    }

    #[test]
    fn the_default_context_and_no_context_name_nothing() {
        let default = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":"default"}"#);
        assert_eq!(configured(&default), None);
        assert_eq!(
            configured(&FakeHost::new(HostOs::Linux).var("HOME", "/h")),
            None
        );
        assert_eq!(configured(&FakeHost::new(HostOs::Linux)), None);
        let empty = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":""}"#);
        assert_eq!(configured(&empty), None);
    }

    #[test]
    fn an_explicit_context_without_a_settings_folder_is_a_configured_engine_that_is_missing() {
        let host = FakeHost::new(HostOs::Linux).var("DOCKER_CONTEXT", "desktop-linux");
        let configured = configured(&host).unwrap();
        assert_eq!(configured.source, "the Docker context desktop-linux");
        assert!(configured.endpoint.unwrap_err().contains("DOCKER_CONFIG"));
    }

    #[test]
    fn a_context_that_cannot_be_read_is_reported() {
        let missing = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":"gone"}"#);
        assert!(
            configured(&missing)
                .unwrap()
                .endpoint
                .unwrap_err()
                .contains("not in")
        );

        let no_endpoint = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":"c"}"#)
            .file(
                "/h/.docker/contexts/meta/1/meta.json",
                r#"{"Name":"c","Endpoints":{}}"#,
            );
        assert!(
            configured(&no_endpoint)
                .unwrap()
                .endpoint
                .unwrap_err()
                .contains("no Docker endpoint")
        );

        let remote = FakeHost::new(HostOs::Linux)
            .var("HOME", "/h")
            .file("/h/.docker/config.json", r#"{"currentContext":"c"}"#)
            .file(
                "/h/.docker/contexts/meta/1/meta.json",
                &meta("c", "ssh://me@build"),
            );
        assert!(
            configured(&remote)
                .unwrap()
                .endpoint
                .unwrap_err()
                .contains("ssh")
        );
    }

    #[test]
    fn windows_tries_docker_desktop_the_default_pipe_and_podman() {
        let pipes = well_known(&FakeHost::new(HostOs::Windows));
        assert_eq!(
            pipes.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "npipe:////./pipe/dockerDesktopLinuxEngine",
                "npipe:////./pipe/docker_engine",
                "npipe:////./pipe/podman-machine-default",
            ]
        );
    }

    #[test]
    fn linux_tries_the_sockets_that_exist() {
        let host = FakeHost::new(HostOs::Linux)
            .var("HOME", "/home/me")
            .var("XDG_RUNTIME_DIR", "/run/user/1000")
            .socket("/var/run/docker.sock")
            .socket("/run/user/1000/podman/podman.sock");
        assert_eq!(
            well_known(&host),
            [
                Endpoint::Unix("/var/run/docker.sock".into()),
                Endpoint::Unix("/run/user/1000/podman/podman.sock".into()),
            ]
        );
        assert!(well_known(&FakeHost::new(HostOs::Linux)).is_empty());
    }

    #[test]
    fn macos_tries_docker_desktops_socket_and_podmans() {
        let host = FakeHost::new(HostOs::MacOs)
            .var("HOME", "/Users/me")
            .socket("/Users/me/.docker/run/docker.sock")
            .socket("/Users/me/.local/share/containers/podman/machine/podman.sock");
        assert_eq!(well_known(&host).len(), 2);
    }

    #[test]
    fn macos_finds_every_podman_machine_api_socket_under_tmpdir() {
        let host = FakeHost::new(HostOs::MacOs)
            .var("HOME", "/Users/me")
            .var("TMPDIR", "/var/folders/9k/T/")
            .socket("/var/folders/9k/T/podman/work-api.sock")
            .socket("/var/folders/9k/T/podman/podman-machine-default-api.sock")
            // Not an API socket, and not in the folder.
            .socket("/var/folders/9k/T/podman/podman-machine-default-gvproxy.sock")
            .socket("/var/folders/9k/T/podman/podman-machine-default.sock")
            .socket("/var/folders/9k/T/other/stray-api.sock")
            .socket("/Users/me/.docker/run/docker.sock");
        assert_eq!(
            well_known(&host),
            [
                Endpoint::Unix("/Users/me/.docker/run/docker.sock".into()),
                Endpoint::Unix("/var/folders/9k/T/podman/podman-machine-default-api.sock".into()),
                Endpoint::Unix("/var/folders/9k/T/podman/work-api.sock".into()),
            ]
        );
        // Without TMPDIR Podman uses /tmp.
        let host = FakeHost::new(HostOs::MacOs).socket("/tmp/podman/m1-api.sock");
        assert_eq!(
            well_known(&host),
            [Endpoint::Unix("/tmp/podman/m1-api.sock".into())]
        );
    }

    #[test]
    fn the_system_host_lists_files_and_not_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a-api.sock"), "").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert_eq!(
            SystemHost.files(dir.path()),
            [dir.path().join("a-api.sock")]
        );
        assert!(SystemHost.files(&dir.path().join("missing")).is_empty());
    }
}
