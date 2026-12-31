// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Live-test configuration using the repository's shared test environment:
//! `DB_HOST`, `DB_PORT`, `DB_USERNAME`, `SQL_PASSWORD` (or `/tmp/password`),
//! `DB_DATABASE`, `TRUST_SERVER_CERTIFICATE`, and `CERT_HOST_NAME`, optionally
//! loaded from a `.env` file. `DB_INTEGRATED_SECURITY=true` selects integrated
//! authentication instead; otherwise live tests skip when no password is available.
//! `DB_NAMED_PIPE` optionally selects an explicit named-pipe endpoint.
//! `DB_ENCRYPT=false` permits servers without TLS, such as LocalDB.
//!
//! Test crates declare this as `pub mod common;` so helpers unused by a given
//! test binary are not reported as dead code.

use std::env;

use mssql_rs::{AuthMethod, Config, EncryptionLevel};

/// Capabilities a reduced SQL engine, such as the `azure-sql-db-server` container
/// used for Linux ARM, can lack. `DB_CAPABILITIES` lists the missing ones and is
/// set only by the capability probe, so full SQL Server jobs never skip.
/// Keep in sync with `.pipeline/scripts/probe-sql-capabilities.sh`.
const KNOWN_CAPABILITIES: &[&str] = &[
    "use_database",
    "cross_database_reference",
    "alter_database",
    "create_schema",
    "login_system_db",
    "system_dbs_listed",
    "alias_type_names",
    "utf8_binary_fetch",
];

/// Returns true, after recording the skip, when the server declared `capability`
/// missing; the caller returns early. Unknown names panic so a typo cannot
/// silently skip or run a test. Call from the test body: the skip is attributed
/// to the current thread's name, which libtest sets to the test path.
///
/// Skips are appended to `DB_CAPABILITY_SKIP_LOG` when set; the pipeline checks
/// them against `.pipeline/arm-capability-skips.txt`.
pub fn capability_missing(capability: &str) -> bool {
    assert!(
        KNOWN_CAPABILITIES.contains(&capability),
        "unknown capability {capability:?}"
    );
    let declared = env::var("DB_CAPABILITIES").unwrap_or_default();
    let mut missing = false;
    for name in declared.split([',', ' ']).filter(|name| !name.is_empty()) {
        assert!(
            KNOWN_CAPABILITIES.contains(&name),
            "DB_CAPABILITIES names unknown capability {name:?}"
        );
        missing |= name == capability;
    }
    if !missing {
        return false;
    }

    let exe = std::env::current_exe().ok();
    let binary = exe
        .as_deref()
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .map(|stem| match stem.rsplit_once('-') {
            Some((name, hash)) if hash.len() == 16 => name,
            _ => stem,
        })
        .unwrap_or("unknown");
    let thread = std::thread::current();
    let entry = format!(
        "{capability} {}::{binary}::{}",
        env!("CARGO_PKG_NAME"),
        thread.name().unwrap_or("unknown")
    );
    eprintln!("Skipping: server lacks capability: {entry}");
    if let Ok(path) = env::var("DB_CAPABILITY_SKIP_LOG") {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open DB_CAPABILITY_SKIP_LOG");
        writeln!(log, "{entry}").expect("record capability skip");
    }
    true
}

pub fn load_env() {
    if let Err(err) = dotenv::dotenv() {
        assert!(err.not_found(), "invalid .env file: {err}");
    }
}

pub fn password() -> Option<String> {
    load_env();
    env::var("SQL_PASSWORD").ok().or_else(|| {
        std::fs::read_to_string("/tmp/password")
            .ok()
            .map(|password| password.trim().to_string())
    })
}

pub fn user_name() -> String {
    env::var("DB_USERNAME").unwrap_or_else(|_| "sa".into())
}

pub fn database() -> String {
    env::var("DB_DATABASE").unwrap_or_else(|_| "master".into())
}

/// Endpoint, database, and authentication without TLS trust settings,
/// for tests that control certificate validation themselves.
pub fn base_config() -> Option<Config> {
    load_env();
    let integrated = env::var("DB_INTEGRATED_SECURITY")
        .map(|value| {
            value
                .parse::<bool>()
                .expect("DB_INTEGRATED_SECURITY must be true or false")
        })
        .unwrap_or(false);
    let authentication = if integrated {
        AuthMethod::integrated()
    } else {
        AuthMethod::sql_server(user_name(), password()?)
    };
    let port = env::var("DB_PORT")
        .map(|port| port.parse().expect("DB_PORT must be a valid port"))
        .unwrap_or(1433);
    let mut config = Config::new();
    config
        .host(env::var("DB_HOST").unwrap_or_else(|_| "localhost".into()))
        .port(port)
        .database(database())
        .authentication(authentication);
    if let Ok(pipe) = env::var("DB_NAMED_PIPE") {
        config.named_pipe(Some(pipe));
    }
    Some(config)
}

pub fn trust_server_certificate() -> bool {
    env::var("TRUST_SERVER_CERTIFICATE")
        .map(|value| value.parse().unwrap_or(false))
        .unwrap_or(false)
}

pub fn apply_certificate_settings(config: &mut Config) {
    if let Ok(encrypt) = env::var("DB_ENCRYPT")
        && !encrypt
            .parse::<bool>()
            .expect("DB_ENCRYPT must be true or false")
    {
        config.encryption(EncryptionLevel::Off);
    }
    if trust_server_certificate() {
        config.trust_cert();
    }
    if let Ok(host_name) = env::var("CERT_HOST_NAME") {
        config.host_name_in_certificate(host_name);
    }
}

pub fn live_config() -> Option<Config> {
    let mut config = base_config()?;
    apply_certificate_settings(&mut config);
    Some(config)
}

/// Exits the test process successfully when no password is configured.
pub fn live_config_or_exit() -> Config {
    live_config().unwrap_or_else(|| {
        eprintln!("No SQL password or integrated authentication configured; skipping live test");
        std::process::exit(0);
    })
}
