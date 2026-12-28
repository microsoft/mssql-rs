// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! `--runtime` values that cannot be used stop `create mssql` before anything
//! is made. They need no container runtime, so they run with the other tests.

#![cfg(target_pointer_width = "64")]

use mssql_sqlcmd::modern::run;

#[test]
fn runtimes_that_cannot_be_chosen_fail_before_anything_is_made() {
    let folder = tempfile::tempdir().unwrap();
    for runtime in [
        // A name no runtime answers to.
        "wslc",
        // Addresses that are not on this computer, not supported, or nothing.
        "tcp://10.0.0.1:2375",
        "ssh://me@elsewhere",
        "unix:///no/such/runtime.sock",
        "npipe:////./pipe/no-such-pipe-for-sqlcmd",
        "npipe:////./other/x",
    ] {
        let config = folder.path().join("sqlconfig");
        let code = run([
            "sqlcmd",
            "create",
            "mssql",
            "--accept-eula",
            "--runtime",
            runtime,
            "--sqlconfig",
            config.to_str().unwrap(),
        ]);
        assert_eq!(code, 1, "{runtime}");
        // The config file may exist, as go-sqlcmd makes it, but holds nothing.
        let text = std::fs::read_to_string(&config).unwrap_or_default();
        assert!(!text.contains("endpoints:\n-"), "{runtime}: {text}");
    }
}
