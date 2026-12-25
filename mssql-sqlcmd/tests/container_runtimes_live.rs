// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Drives real container runtimes through the engine adapter: pull, create,
//! start, read the log, run a command, stop and remove.
//!
//! These need a runtime that is running, so they are ignored by default:
//!
//! ```text
//! cargo test -p mssql-sqlcmd --test container_runtimes_live -- --ignored --nocapture
//! ```
//!
//! `SQLCMD_LIVE_RUNTIMES` lists what to drive, separated by commas: names or
//! addresses, as `--runtime` takes them. It defaults to `auto`.

#![cfg(target_pointer_width = "64")]

use std::net::{IpAddr, Ipv4Addr};

use mssql_sqlcmd::container::{
    ContainerRuntime, EnvVar, LogWait, Platform, PortBinding, RunSpec, RuntimeCatalog,
    RuntimeRequest,
};

const IMAGE: &str = "docker.io/library/alpine:3.20";

fn requests() -> Vec<RuntimeRequest> {
    std::env::var("SQLCMD_LIVE_RUNTIMES")
        .unwrap_or_else(|_| "auto".to_string())
        .split(',')
        .map(|text| text.parse().expect("a runtime name, address or auto"))
        .collect()
}

/// Removes the container however the test ends.
struct Cleanup<'a> {
    runtime: &'a dyn ContainerRuntime,
    id: Option<mssql_sqlcmd::container::ContainerId>,
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            let _ = self.runtime.stop(id);
            let _ = self.runtime.remove(id);
        }
    }
}

#[test]
#[ignore = "needs a running container runtime"]
fn a_container_lives_its_whole_life_on_each_runtime() {
    let catalog = RuntimeCatalog::standard();
    for request in requests() {
        let selected = catalog
            .select(&request)
            .unwrap_or_else(|error| panic!("{request}: {error:?}"));
        println!(
            "--- {request}: {} at {} ({:?}); also found: {:?}",
            selected.identity.display,
            selected.destination.address,
            selected.origin,
            selected
                .others
                .iter()
                .map(|other| other.identity.name.as_str())
                .collect::<Vec<_>>()
        );
        let runtime = selected.runtime.as_ref();
        let platform = Platform {
            os: "linux".into(),
            architecture: "amd64".into(),
        };

        let mut progress = 0;
        runtime
            .pull(IMAGE, Some(&platform), &mut |_| progress += 1)
            .expect("the image downloads");
        println!("pulled, {progress} progress lines");

        let mut cleanup = Cleanup { runtime, id: None };
        let name = format!("sqlcmd-live-{}", std::process::id());
        let spec = RunSpec {
            image: IMAGE.into(),
            name: Some(name),
            hostname: Some("livehost".into()),
            platform: Some(platform),
            env: vec![EnvVar::new("SECRET_VALUE", "s3cr3t")],
            ports: vec![PortBinding {
                host_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                host_port: 18095,
                container_port: 80,
            }],
            tty: true,
            command: vec![
                "sh".into(),
                "-c".into(),
                "echo The-default-language; echo SECRET=$SECRET_VALUE; while true; do sleep 1; done"
                    .into(),
            ],
        };
        let id = runtime.run(&spec).expect("the container runs");
        cleanup.id = Some(id.clone());
        println!("running as {id}");

        assert!(runtime.inspect(&id).unwrap().expect("it exists").running);
        assert_eq!(
            runtime
                .wait_for_log(
                    &id,
                    "The-default-language",
                    Some(std::time::Duration::from_secs(30))
                )
                .unwrap(),
            LogWait::Found
        );

        let output = runtime
            .exec_with_env(
                &id,
                &[EnvVar::new("FOO", "bar baz")],
                &["sh", "-c", "echo $FOO; echo oops >&2; exit 3"],
            )
            .unwrap();
        assert_eq!(output.stdout.trim(), "bar baz");
        assert_eq!(output.stderr.trim(), "oops");
        assert_eq!(output.exit_code, Some(3));

        let found = runtime
            .exec(&id, &["find", "/etc", "-name", "alpine-release"])
            .unwrap();
        assert!(found.stdout.contains("alpine-release"), "{found:?}");

        runtime.stop(&id).expect("it stops");
        assert!(!runtime.inspect(&id).unwrap().expect("it exists").running);
        runtime.start(&id).expect("it starts again");
        assert!(runtime.inspect(&id).unwrap().unwrap().running);
        runtime.stop(&id).unwrap();
        runtime.remove(&id).expect("it is removed");
        assert!(runtime.inspect(&id).unwrap().is_none(), "it is gone");
        cleanup.id = None;
        println!("whole life ok");
    }
}

#[test]
#[ignore = "needs a running container runtime"]
fn an_image_that_does_not_exist_fails_the_download_with_a_reason() {
    let catalog = RuntimeCatalog::standard();
    let request = requests().remove(0);
    let selected = catalog
        .select(&request)
        .unwrap_or_else(|error| panic!("{request}: {error:?}"));
    let platform = Platform {
        os: "linux".into(),
        architecture: "amd64".into(),
    };
    let error = selected
        .runtime
        .pull(
            "docker.io/library/sqlcmd-no-such-image-xyz:1",
            Some(&platform),
            &mut |_| {},
        )
        .unwrap_err();
    println!("{error}");
}
