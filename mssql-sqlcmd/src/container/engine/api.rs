// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The Docker Engine API's requests and answers, as far as sqlcmd uses them.
//!
//! Field names are the API's, which writes them in Pascal case.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// What `GET /version` answers.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Version {
    #[serde(rename = "Version")]
    pub version: String,
    #[serde(rename = "ApiVersion")]
    pub api_version: String,
    #[serde(rename = "MinAPIVersion")]
    pub min_api_version: String,
    #[serde(rename = "Platform")]
    pub platform: Platform,
    #[serde(rename = "Components")]
    pub components: Vec<Component>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Platform {
    #[serde(rename = "Name")]
    pub name: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Component {
    #[serde(rename = "Name")]
    pub name: String,
}

/// The body of `POST /containers/create`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateBody<'a> {
    pub image: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostname: Option<&'a str>,
    pub tty: bool,
    pub env: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cmd: Vec<&'a str>,
    pub exposed_ports: BTreeMap<String, Empty>,
    pub host_config: HostConfig,
}

/// `{}`, which the API uses for a set whose members carry no data.
#[derive(Debug, Serialize)]
pub struct Empty {}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct HostConfig {
    pub port_bindings: BTreeMap<String, Vec<PortBinding>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct PortBinding {
    pub host_ip: String,
    pub host_port: String,
}

#[derive(Debug, Deserialize)]
pub struct Created {
    #[serde(rename = "Id")]
    pub id: String,
}

/// What `GET /containers/{id}/json` answers, of which sqlcmd reads what the
/// container is for, whether it runs, and where its ports are published.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Inspected {
    #[serde(rename = "State")]
    pub state: InspectedState,
    #[serde(rename = "Config")]
    pub config: InspectedConfig,
    #[serde(rename = "NetworkSettings")]
    pub network: InspectedNetwork,
    #[serde(rename = "HostConfig")]
    pub host_config: InspectedHostConfig,
}

impl Inspected {
    /// Where the container's port published as `host_port` is reached from
    /// this computer: the address it was published on, with the address that
    /// means every interface read as the loopback one. What the engine says it
    /// published is read first, and what was asked for when the container was
    /// made when it says nothing, as it does for one that is not running. A
    /// port published on both address families is reached over IPv4.
    pub fn published_address(&self, host_port: u16) -> Option<String> {
        let wanted = host_port.to_string();
        [&self.network.ports, &self.host_config.port_bindings]
            .into_iter()
            .find_map(|published| {
                let mut reached: Vec<IpAddr> = published
                    .iter()
                    // The key is `port/protocol`; TCP and UDP publish the same
                    // host port independently, and SQL Server is TCP.
                    .filter(|(key, _)| {
                        key.rsplit_once('/')
                            .is_none_or(|(_, protocol)| protocol.eq_ignore_ascii_case("tcp"))
                    })
                    .flat_map(|(_, bindings)| bindings.iter().flatten())
                    .filter(|binding| binding.host_port == wanted)
                    .map(|binding| reachable(&binding.host_ip))
                    .collect();
                // A stable sort keeps the engine's order within a family.
                reached.sort_by_key(|address| address.is_ipv6());
                reached.first().map(IpAddr::to_string)
            })
    }
}

/// The address to connect to for a port published on `host_ip`, which is empty
/// when the engine was not told one.
fn reachable(host_ip: &str) -> IpAddr {
    match host_ip.trim().parse::<IpAddr>() {
        Ok(IpAddr::V4(address)) if !address.is_unspecified() => IpAddr::V4(address),
        Ok(IpAddr::V6(address)) if !address.is_unspecified() => IpAddr::V6(address),
        Ok(IpAddr::V6(_)) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        _ => IpAddr::V4(Ipv4Addr::LOCALHOST),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InspectedNetwork {
    /// By `port/protocol`; `null` for a port that is exposed and not published.
    #[serde(rename = "Ports")]
    pub ports: BTreeMap<String, Option<Vec<InspectedBinding>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InspectedHostConfig {
    #[serde(rename = "PortBindings")]
    pub port_bindings: BTreeMap<String, Option<Vec<InspectedBinding>>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InspectedBinding {
    #[serde(rename = "HostIp")]
    pub host_ip: String,
    #[serde(rename = "HostPort")]
    pub host_port: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InspectedState {
    #[serde(rename = "Running")]
    pub running: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct InspectedConfig {
    #[serde(rename = "Tty")]
    pub tty: bool,
}

/// The body of `POST /containers/{id}/exec`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecBody<'a> {
    pub attach_stdout: bool,
    pub attach_stderr: bool,
    pub tty: bool,
    pub cmd: Vec<&'a str>,
    pub env: Vec<String>,
}

/// The body of `POST /exec/{id}/start`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ExecStartBody {
    pub detach: bool,
    pub tty: bool,
}

/// What `GET /exec/{id}/json` answers.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ExecInspected {
    #[serde(rename = "Running")]
    pub running: bool,
    /// `null` while the command runs.
    #[serde(rename = "ExitCode")]
    pub exit_code: Option<i32>,
}

/// The body of an error answer.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct ErrorBody {
    pub message: String,
}

/// One line of what an image download streams.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct PullProgress {
    pub status: String,
    pub id: String,
    pub error: String,
}

impl PullProgress {
    /// The line as a person reads it.
    pub fn text(&self) -> String {
        match (self.id.is_empty(), self.status.is_empty()) {
            (_, true) => String::new(),
            (true, false) => self.status.clone(),
            (false, false) => format!("{}: {}", self.id, self.status),
        }
    }
}

/// What is left as it is in a URL's path or query: letters, digits and
/// `-` `.` `_` `~`, the characters that are safe anywhere in one.
const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Escapes `text` for a place in a URL, leaving the characters that are safe
/// anywhere in it.
pub fn url_encode(text: &str) -> String {
    utf8_percent_encode(text, UNRESERVED).to_string()
}

/// An image reference split as the download request takes it: the repository,
/// and the tag when the reference has one. A digest stays with the repository.
pub fn split_reference(image: &str) -> (&str, Option<&str>) {
    if image.contains('@') {
        return (image, None);
    }
    let last_slash = image.rfind('/').map_or(0, |index| index + 1);
    match image[last_slash..].rfind(':') {
        Some(colon) => {
            let colon = last_slash + colon;
            (&image[..colon], Some(&image[colon + 1..]))
        }
        None => (image, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_published_address_is_the_one_of_the_tcp_binding() {
        let inspected: Inspected = serde_json::from_str(
            r#"{"NetworkSettings":{"Ports":{
                "123/udp":[{"HostIp":"127.0.0.1","HostPort":"1434"}],
                "1433/tcp":[{"HostIp":"127.0.0.2","HostPort":"1434"}]}}}"#,
        )
        .unwrap();
        assert_eq!(
            inspected.published_address(1434).as_deref(),
            Some("127.0.0.2")
        );
        // A port only UDP published is not one SQL Server is reached on.
        let udp_only: Inspected = serde_json::from_str(
            r#"{"HostConfig":{"PortBindings":{"123/UDP":[{"HostIp":"::1","HostPort":"1434"}]}}}"#,
        )
        .unwrap();
        assert_eq!(udp_only.published_address(1434), None);
    }

    #[test]
    fn the_create_body_names_its_fields_as_the_api_does() {
        let mut exposed = BTreeMap::new();
        exposed.insert("1433/tcp".to_string(), Empty {});
        let mut bindings = BTreeMap::new();
        bindings.insert(
            "1433/tcp".to_string(),
            vec![PortBinding {
                host_ip: "0.0.0.0".into(),
                host_port: "1434".into(),
            }],
        );
        let body = CreateBody {
            image: "mcr.microsoft.com/mssql/server:latest",
            hostname: Some("db"),
            tty: true,
            env: vec!["ACCEPT_EULA=Y".into()],
            cmd: Vec::new(),
            exposed_ports: exposed,
            host_config: HostConfig {
                port_bindings: bindings,
            },
        };
        assert_eq!(
            serde_json::to_string(&body).unwrap(),
            r#"{"Image":"mcr.microsoft.com/mssql/server:latest","Hostname":"db","Tty":true,"Env":["ACCEPT_EULA=Y"],"ExposedPorts":{"1433/tcp":{}},"HostConfig":{"PortBindings":{"1433/tcp":[{"HostIp":"0.0.0.0","HostPort":"1434"}]}}}"#
        );
    }

    #[test]
    fn the_create_body_leaves_out_what_is_not_given() {
        let body = CreateBody {
            image: "i",
            hostname: None,
            tty: false,
            env: Vec::new(),
            cmd: vec!["sleep", "1"],
            exposed_ports: BTreeMap::new(),
            host_config: HostConfig {
                port_bindings: BTreeMap::new(),
            },
        };
        let json = serde_json::to_string(&body).unwrap();
        assert!(!json.contains("Hostname"), "{json}");
        assert!(json.contains(r#""Cmd":["sleep","1"]"#), "{json}");
    }

    #[test]
    fn reads_what_podman_and_docker_say_about_themselves() {
        let podman = r#"{"Platform":{"Name":"linux/amd64/fedora-44"},"Components":[{"Name":"Podman Engine","Version":"5.8.11"}],"Version":"5.8.11","ApiVersion":"1.44","MinAPIVersion":"1.24","GitCommit":"2fe8","KernelVersion":"6.18"}"#;
        let version: Version = serde_json::from_str(podman).unwrap();
        assert_eq!(version.api_version, "1.44");
        assert_eq!(version.min_api_version, "1.24");
        assert_eq!(version.components[0].name, "Podman Engine");
        // Fields the engine leaves out are empty, not errors.
        let version: Version = serde_json::from_str(r#"{"ApiVersion":"1.57"}"#).unwrap();
        assert_eq!(version.min_api_version, "");
        assert!(version.components.is_empty());
    }

    #[test]
    fn reads_the_state_and_terminal_of_a_container() {
        let inspected: Inspected = serde_json::from_str(
            r#"{"Id":"x","State":{"Status":"running","Running":true},"Config":{"Tty":true,"Env":["A=b"]}}"#,
        )
        .unwrap();
        assert!(inspected.state.running && inspected.config.tty);
    }

    #[test]
    fn a_command_still_running_has_no_exit_code() {
        let running: ExecInspected =
            serde_json::from_str(r#"{"Running":true,"ExitCode":null}"#).unwrap();
        assert!(running.running && running.exit_code.is_none());
        let done: ExecInspected =
            serde_json::from_str(r#"{"Running":false,"ExitCode":3}"#).unwrap();
        assert_eq!(done.exit_code, Some(3));
    }

    #[test]
    fn progress_lines_read_as_a_person_would() {
        let line = |json| serde_json::from_str::<PullProgress>(json).unwrap().text();
        assert_eq!(
            line(r#"{"status":"Pulling from library/alpine","id":"3.20"}"#),
            "3.20: Pulling from library/alpine"
        );
        assert_eq!(
            line(r#"{"status":"Digest: sha256:abc"}"#),
            "Digest: sha256:abc"
        );
        assert_eq!(line(r#"{"stream":"x"}"#), "");
    }

    #[test]
    fn url_encoding_keeps_unreserved_characters_only() {
        assert_eq!(url_encode("linux/amd64"), "linux%2Famd64");
        assert_eq!(url_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(url_encode("mssql-1.2_x~"), "mssql-1.2_x~");
        assert_eq!(url_encode("é"), "%C3%A9");
    }

    /// What the encoding was before it used `percent-encoding`, byte for byte.
    fn hand_written_url_encode(text: &str) -> String {
        let mut encoded = String::with_capacity(text.len());
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    encoded.push(char::from(byte));
                }
                other => encoded.push_str(&format!("%{other:02X}")),
            }
        }
        encoded
    }

    #[test]
    fn url_encoding_is_what_the_hand_written_one_gave_for_everything_it_is_given() {
        // Every character there is, then what ids, names, images and
        // platforms look like.
        let every_character: String = (0..=0x10FFFFu32).filter_map(char::from_u32).collect();
        let corpus = [
            "",
            "c0ffee",
            "a/b c",
            "my sql",
            "mcr.microsoft.com/mssql/server",
            "mcr.microsoft.com%2Fmssql",
            "alpine@sha256:abc123",
            "2022-latest",
            "linux/amd64",
            "linux/arm64/v8",
            "50%off & 100% 😀 데이터 密码 Ünï",
            "~-._",
            "\u{0}\r\n\t",
            every_character.as_str(),
        ];
        for text in corpus {
            assert_eq!(url_encode(text), hand_written_url_encode(text));
        }
    }

    #[test]
    fn references_split_into_repository_and_tag() {
        assert_eq!(
            split_reference("mcr.microsoft.com/mssql/server:2022-latest"),
            ("mcr.microsoft.com/mssql/server", Some("2022-latest"))
        );
        assert_eq!(split_reference("alpine"), ("alpine", None));
        assert_eq!(
            split_reference("localhost:5000/team/app"),
            ("localhost:5000/team/app", None)
        );
        assert_eq!(
            split_reference("localhost:5000/team/app:v1"),
            ("localhost:5000/team/app", Some("v1"))
        );
        assert_eq!(
            split_reference("alpine@sha256:abc"),
            ("alpine@sha256:abc", None)
        );
    }
}
