// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{env, sync::OnceLock};

pub fn mars_enabled() -> bool {
    static MODE: OnceLock<bool> = OnceLock::new();
    *MODE.get_or_init(|| match env::var("BENCH_MARS").as_deref() {
        Err(env::VarError::NotPresent) | Ok("off") => false,
        Ok("on") => true,
        _ => panic!("BENCH_MARS must be off or on"),
    })
}

pub fn require_server() -> bool {
    // Implicit all-target test discovery may have no database. A measurement
    // or an explicitly selected mode must never silently skip the workload.
    env::args_os().any(|arg| arg == "--bench")
        || env::var_os("BENCH_MARS").is_some()
        || matches!(env::var("BENCH_REQUIRE_SERVER"), Ok(v) if !v.is_empty() && v != "0")
}
