// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use std::{
    collections::{BTreeSet, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    process::Command,
    sync::Arc,
};

use super::*;
use pyo3::types::IntoPyDict;

fn options(py: Python<'_>) -> Bound<'_, PyDict> {
    [
        ("server", "tcp:localhost,1433"),
        ("user_name", "pool-key-user"),
        ("password", "dummy-password"),
        ("multi_subnet_failover", "No"),
    ]
    .into_py_dict(py)
    .unwrap()
}

fn prepared(options: &Bound<'_, PyDict>) -> PreparedSqlConnection {
    prepare_sql_connection(options).unwrap()
}

#[test]
#[ignore = "Requires an installed mssql-python parser and its native bindings"]
fn python_parser_builds_compatible_keys() {
    use pyo3::types::{PyCFunction, PyModule, PyTuple};
    use std::ffi::CString;

    Python::attach(|py| {
        let compare = PyCFunction::new_closure(
            py,
            None,
            None,
            |args: &Bound<'_, PyTuple>, _| -> PyResult<bool> {
                let left = args.get_item(0)?;
                let right = args.get_item(1)?;
                Ok(prepare_sql_connection(left.cast::<PyDict>()?)?.key
                    == prepare_sql_connection(right.cast::<PyDict>()?)?.key)
            },
        )
        .unwrap();
        let code = CString::new(include_str!("parser_tests.py")).unwrap();
        let module = PyModule::from_code(
            py,
            &code,
            c"pool_key_parser_tests.py",
            c"pool_key_parser_tests",
        )
        .unwrap();
        module
            .getattr("verify_pool_keys")
            .unwrap()
            .call1((compare,))
            .unwrap();
        let compare_identity = PyCFunction::new_closure(
            py,
            None,
            None,
            |args: &Bound<'_, PyTuple>, _| -> PyResult<bool> {
                let key = |index| -> PyResult<_> {
                    Ok(prepare_connection(
                        args.get_item(index)?.cast::<PyDict>()?,
                        None,
                        Some("tenant"),
                        None,
                    )?
                    .key)
                };
                Ok(key(0)? == key(1)?)
            },
        )
        .unwrap();
        module
            .getattr("verify_managed_identity_pool_keys")
            .unwrap()
            .call1((compare_identity,))
            .unwrap();
    });
}

#[test]
fn every_accepted_option_has_a_partition_or_equivalence_case() {
    Python::attach(|py| {
        let cases = [
            ("server", "tcp:localhost,1434", true),
            ("user_name", "another-user", true),
            ("password", "another-password", true),
            ("database", "CaseSensitiveDatabase", true),
            ("application_name", "CaseSensitiveApplication", true),
            ("authentication", "SqlPassword", false),
            ("trusted_connection", "No", false),
            ("encryption", "Optional", true),
            ("trust_server_certificate", "Yes", true),
            ("host_name_in_certificate", "localhost", true),
            ("server_certificate", "certificate.pem", true),
            ("server_spn", "MSSQLSvc/localhost:1433", true),
            ("multi_subnet_failover", "Yes", true),
            ("application_intent", "ReadOnly", true),
            ("ip_address_preference", "IPv6First", true),
        ];
        let integer_cases = [
            ("application_id", 0x8000_u64),
            ("driver_properties", 0x8000_0000_0000_0000),
            ("packet_size", 16000),
            ("connect_retry_count", 2),
            ("connect_retry_interval", 11),
            ("keep_alive", 31000),
            ("keep_alive_interval", 2000),
            ("connect_timeout", 16),
        ];
        let expected = STRING_OPTIONS
            .iter()
            .chain(INTEGER_OPTIONS)
            .chain(USER_AGENT_OPTIONS)
            .copied()
            .collect::<BTreeSet<_>>();
        let covered = cases
            .iter()
            .map(|case| case.0)
            .chain(integer_cases.iter().map(|case| case.0))
            .collect::<BTreeSet<_>>();
        assert_eq!(covered, expected);

        let baseline = prepared(&options(py));
        for (field, value, partitions) in cases {
            let input = options(py);
            input.set_item(field, value).unwrap();
            let changed = prepared(&input);
            assert_eq!(changed.key != baseline.key, partitions, "{field}");
        }
        for (field, value) in integer_cases {
            let input = options(py);
            input.set_item(field, value).unwrap();
            let changed = prepared(&input);
            assert_ne!(changed.key, baseline.key, "{field}");
            assert_eq!(changed.spec.expected_auth(), baseline.spec.expected_auth());
        }
    });
}

#[test]
fn equivalent_spellings_orderings_and_defaults_have_equal_keys() {
    Python::attach(|py| {
        let baseline = prepared(&options(py));
        for (field, value) in [
            ("authentication", "sQlPaSsWoRd"),
            ("trusted_connection", "nO"),
            ("encryption", "YES"),
            ("encryption", "mandatory"),
            ("trust_server_certificate", "nO"),
            ("application_intent", "readWRITE"),
            ("ip_address_preference", "useplatformdefault"),
            ("application_name", "mssql-python"),
        ] {
            let input = options(py);
            input.set_item(field, value).unwrap();
            assert_eq!(prepared(&input).key, baseline.key, "{field}");
        }
        for (field, value) in [
            ("application_id", 0),
            ("driver_properties", 0),
            ("packet_size", 8000),
            ("connect_retry_count", 1),
            ("connect_retry_interval", 10),
            ("keep_alive", 30000),
            ("keep_alive_interval", 1000),
            ("connect_timeout", 15),
        ] {
            let input = options(py);
            input.set_item(field, value).unwrap();
            assert_eq!(prepared(&input).key, baseline.key, "{field}");
        }
        let reversed = options(py);
        reversed.clear();
        for (field, value) in [
            ("password", "dummy-password"),
            ("multi_subnet_failover", "No"),
            ("user_name", "pool-key-user"),
            ("server", "tcp:localhost,1433"),
        ] {
            reversed.set_item(field, value).unwrap();
        }
        assert_eq!(prepared(&reversed).key, baseline.key);
    });
}

#[test]
fn packet_size_uses_odbc_zero_default_and_clamping() {
    Python::attach(|py| {
        for (requested, effective) in [
            (0_u32, 8000_u16),
            (1, 512),
            (511, 512),
            (512, 512),
            (32768, 32768),
            (32769, 32768),
            (u32::MAX, 32768),
        ] {
            let input = options(py);
            input.set_item("packet_size", requested).unwrap();
            let actual = prepared(&input);
            let explicit = options(py);
            explicit.set_item("packet_size", effective).unwrap();
            assert_eq!(actual.spec.context().packet_size, effective);
            assert_eq!(actual.key, prepared(&explicit).key);
        }
        let input = options(py);
        input.set_item("packet_size", 1).unwrap();
        prepared(&input);
        assert_eq!(
            input
                .get_item("packet_size")
                .unwrap()
                .unwrap()
                .extract::<u32>()
                .unwrap(),
            1
        );
    });
}

#[test]
fn private_preparation_does_not_change_direct_connection_defaults() {
    Python::attach(|py| {
        let input = options(py);
        let direct = PyCoreConnection::dict_to_client_context(&input).unwrap();
        let private = prepared(&input);
        assert_eq!(direct.packet_size, 4096);
        assert_eq!(private.spec.context().packet_size, 8000);
        assert!(direct.multi_subnet_failover_policy().is_none());
        assert_eq!(direct.password, private.spec.context().password);
        assert_eq!(direct.database, private.spec.context().database);
        assert_eq!(
            direct.connect_timeout,
            private.spec.context().connect_timeout
        );
        assert!(!input.contains("packet_size").unwrap());
    });
}

#[test]
fn unknown_ip_preference_uses_odbc_ipv4_fallback() {
    Python::attach(|py| {
        let unknown = options(py);
        unknown
            .set_item("ip_address_preference", "unknown")
            .unwrap();
        let explicit = options(py);
        explicit
            .set_item("ip_address_preference", "IPv4First")
            .unwrap();
        assert_eq!(prepared(&unknown).key, prepared(&explicit).key);
    });
}

#[test]
fn credentials_database_and_application_values_keep_exact_semantics() {
    Python::attach(|py| {
        for field in ["user_name", "password", "database", "application_name"] {
            let mut keys = std::collections::HashSet::new();
            for value in [
                "Case",
                "case",
                "Case ",
                " Case",
                "a;b=c|d:0",
                "{a}};b",
                "\u{00e9}",
                "e\u{0301}",
                "\u{1f600}",
            ] {
                let input = options(py);
                input.set_item(field, value).unwrap();
                assert!(keys.insert(prepared(&input).key), "{field}");
            }
        }
    });
}

#[test]
fn structured_serialization_cannot_confuse_field_boundaries() {
    Python::attach(|py| {
        for (left, right) in [
            (("ab", "c"), ("a", "bc")),
            (("a;b", "c"), ("a", "b;c")),
            (("a|b", "c"), ("a", "b|c")),
            (("a\":[\"b", "c"), ("a", "b\":[\"c")),
            (("", "x"), ("x", "")),
        ] {
            let first = options(py);
            first.set_item("database", left.0).unwrap();
            first.set_item("password", left.1).unwrap();
            let second = options(py);
            second.set_item("database", right.0).unwrap();
            second.set_item("password", right.1).unwrap();
            assert_ne!(prepared(&first).key, prepared(&second).key);
        }
        let missing = options(py);
        let empty = options(py);
        empty.set_item("database", "").unwrap();
        assert_eq!(prepared(&missing).key, prepared(&empty).key);
        empty.set_item("database", "master").unwrap();
        assert_ne!(prepared(&missing).key, prepared(&empty).key);
    });
}

#[test]
fn authentication_binding_changes_only_with_principal_or_password() {
    Python::attach(|py| {
        let baseline = prepared(&options(py));
        for field in ["user_name", "password"] {
            let input = options(py);
            input.set_item(field, "different").unwrap();
            let actual = prepared(&input);
            assert_ne!(actual.key, baseline.key);
            assert_ne!(actual.spec.expected_auth(), baseline.spec.expected_auth());
        }
        let input = options(py);
        input.set_item("database", "another-db").unwrap();
        let actual = prepared(&input);
        assert_ne!(actual.key, baseline.key);
        assert_eq!(actual.spec.expected_auth(), baseline.spec.expected_auth());
    });
}

#[test]
fn inherited_msf_is_resolved_and_retained_in_the_spec() {
    Python::attach(|py| {
        let input = options(py);
        input.del_item("multi_subnet_failover").unwrap();
        let actual = prepared(&input);
        let enabled = actual
            .spec
            .context()
            .multi_subnet_failover_policy()
            .unwrap()
            .enabled;
        input
            .set_item("multi_subnet_failover", if enabled { "Yes" } else { "No" })
            .unwrap();
        assert_eq!(actual.key, prepared(&input).key);
        let mut cloned = actual.spec.context().clone();
        cloned.prepare_for_connect().unwrap();
        assert_eq!(
            cloned.multi_subnet_failover_policy(),
            actual.spec.context().multi_subnet_failover_policy()
        );
    });
}

#[test]
fn unsupported_authentication_and_attributes_fail_closed() {
    Python::attach(|py| {
        for (field, value) in [
            ("trusted_connection", "Yes"),
            ("trusted_connection", "true"),
            ("authentication", "ActiveDirectoryDefault"),
            ("authentication", "ActiveDirectoryPassword"),
            ("authentication", "ActiveDirectoryIntegrated"),
            ("authentication", "ActiveDirectoryServicePrincipal"),
            ("authentication", "SqlPassword;secret-value"),
            ("access_token", "secret-value"),
            ("entra_id_token_factory", "secret-value"),
            ("attrs_before", "secret-value"),
            ("pool_key", "secret-value"),
            ("driver", "secret-value"),
            ("language", "secret-value"),
            ("mars_enabled", "secret-value"),
            ("workstation_id", "secret-value"),
            ("unknown-secret-value", "secret-value"),
            ("encryption", "true"),
            ("trust_server_certificate", "true"),
            ("multi_subnet_failover", "true"),
            ("application_intent", "secret-value"),
            ("database", "secret-value\0"),
        ] {
            let input = options(py);
            input.set_item(field, value).unwrap();
            let error = prepare_sql_connection(&input).unwrap_err();
            for diagnostic in [error.to_string(), format!("{error:?}")] {
                assert!(!diagnostic.contains("secret-value"));
            }
        }
    });
}

#[test]
fn invalid_integer_types_and_ranges_are_rejected_without_fallback() {
    Python::attach(|py| {
        for field in INTEGER_OPTIONS {
            for value in [-1_i64, i64::from(u32::MAX) + 1] {
                let input = options(py);
                input.set_item(field, value).unwrap();
                assert!(prepare_sql_connection(&input).is_err(), "{field}");
            }
            let input = options(py);
            input.set_item(field, true).unwrap();
            assert!(prepare_sql_connection(&input).is_err(), "{field}");
            input.set_item(field, "100").unwrap();
            assert!(prepare_sql_connection(&input).is_err(), "{field}");
        }
        for (field, value) in [
            ("connect_retry_count", 256),
            ("connect_retry_interval", 0),
            ("connect_retry_interval", 61),
        ] {
            let input = options(py);
            input.set_item(field, value).unwrap();
            assert!(prepare_sql_connection(&input).is_err(), "{field}");
        }
    });
}

#[test]
fn invalid_string_values_have_redacted_errors() {
    Python::attach(|py| {
        for field in STRING_OPTIONS {
            let input = options(py);
            input.set_item(field, 123).unwrap();
            assert!(prepare_sql_connection(&input).is_err(), "{field}");
            input.set_item(field, "sensitive-value\0").unwrap();
            let error = prepare_sql_connection(&input).unwrap_err();
            assert!(!error.to_string().contains("sensitive-value"), "{field}");
            input
                .set_item(field, py.eval(c"chr(0xd800)", None, None).unwrap())
                .unwrap();
            let error = prepare_sql_connection(&input).unwrap_err();
            assert_eq!(error.to_string(), invalid_options().to_string(), "{field}");
        }
    });
}

#[test]
fn preparation_logs_neither_principal_nor_password() {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    struct Writer(Arc<Mutex<Vec<u8>>>);
    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let output = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&output);
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || Writer(Arc::clone(&captured)))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::info!("SQL key redaction capture active");
    Python::attach(|py| {
        let input = options(py);
        input
            .set_item("user_name", "unique-principal-secret")
            .unwrap();
        input
            .set_item("password", "unique-password-secret")
            .unwrap();
        prepared(&input);
        input
            .set_item("encryption", "unique-password-secret")
            .unwrap();
        assert!(prepare_sql_connection(&input).is_err());
    });
    let log = String::from_utf8(output.lock().unwrap().clone()).unwrap();
    assert!(log.contains("SQL key redaction capture active"));
    assert!(!log.contains("unique-principal-secret"));
    assert!(!log.contains("unique-password-secret"));
}

#[test]
fn prepared_values_and_keys_have_redacted_diagnostics() {
    Python::attach(|py| {
        let input = options(py);
        input
            .set_item("password", "unique-password-secret")
            .unwrap();
        let actual = prepared(&input);
        assert_eq!(format!("{actual:?}"), "PreparedSqlConnection([REDACTED])");
        let (key, spec) = actual.into_parts();
        assert_eq!(format!("{key:?}"), "PoolKey([REDACTED])");
        assert_eq!(
            format!("{:?}", spec.expected_auth()),
            "AuthBinding([REDACTED])"
        );
        assert_eq!(spec.context().password, "unique-password-secret");
    });
}

#[test]
fn private_key_material_partitions_both_fingerprints() {
    Python::attach(|py| {
        let context = prepared(&options(py));
        let first = fingerprint(
            context.spec.context().clone(),
            PooledAuth::SqlPassword,
            &[1; 32],
        )
        .unwrap();
        let second = fingerprint(
            context.spec.context().clone(),
            PooledAuth::SqlPassword,
            &[2; 32],
        )
        .unwrap();
        assert_ne!(first.key, second.key);
        assert_ne!(first.spec.expected_auth(), second.spec.expected_auth());
    });
}

#[test]
#[ignore = "Subprocess helper invoked by process_keys_are_private"]
fn emit_process_key_digest() {
    Python::attach(|py| {
        let mut hasher = DefaultHasher::new();
        prepared(&options(py)).key.hash(&mut hasher);
        println!("PROCESS_KEY_DIGEST={}", hasher.finish());
    });
}

#[test]
fn process_keys_are_private() {
    let child = |threads: &str| {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "connection_key::tests::emit_process_key_digest",
                "--ignored",
                "--nocapture",
                "--test-threads",
                threads,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| {
                line.split_once("PROCESS_KEY_DIGEST=")
                    .map(|(_, digest)| digest)
            })
            .expect("child must report an opaque digest")
            .to_owned()
    };
    assert_ne!(child("1"), child("2"));
}

fn exact_context() -> ClientContext {
    let mut context = ClientContext::with_data_source("tcp:localhost,1433");
    context.connect_retry_count = 0;
    context
}

fn opaque_token(id: u8) -> String {
    String::from_utf8(vec![b'a' + id; 32]).unwrap()
}

type ContextMutation = (&'static str, fn(&mut ClientContext));

#[test]
fn exact_token_preparation_reuses_only_identical_tokens() {
    let margin = Duration::from_secs(30);
    let token = opaque_token(1);
    let first = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        margin,
    )
    .unwrap();
    let same = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        margin,
    )
    .unwrap();
    let different = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(opaque_token(2), None).unwrap(),
        margin,
    )
    .unwrap();

    assert_eq!(first.key, same.key);
    assert_eq!(first.spec.expected_auth(), same.spec.expected_auth());
    assert_ne!(first.key, different.key);
    assert_ne!(first.spec.expected_auth(), different.spec.expected_auth());
    assert!(
        first
            .spec
            .context()
            .access_token
            .as_ref()
            .is_some_and(|actual| actual.as_bytes() == token.as_bytes())
    );
    assert_eq!(format!("{first:?}"), "PreparedSqlConnection([REDACTED])");
    assert_eq!(
        format!("{:?}", ResolvedAccessToken::new(token, None).unwrap()),
        "ResolvedAccessToken([REDACTED])"
    );
}

#[test]
fn exact_token_expiry_knowledge_is_explicit_and_conservative() {
    let margin = Duration::from_secs(30);
    let token = opaque_token(3);
    let unknown = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        margin,
    )
    .unwrap();
    let known_expiry = chrono::Utc::now() + chrono::Duration::hours(1);
    let known = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token.clone(), Some(known_expiry)).unwrap(),
        margin,
    )
    .unwrap();
    let later_known = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token, Some(known_expiry + chrono::Duration::minutes(1))).unwrap(),
        margin,
    )
    .unwrap();

    assert_ne!(unknown.key, known.key);
    assert_eq!(known.key, later_known.key);
    assert!(matches!(
        unknown.spec.exact_token_expiry(),
        Some(TokenExpiry::UnknownRawToken)
    ));
    assert!(matches!(
        known.spec.exact_token_expiry(),
        Some(TokenExpiry::Known(validity)) if validity.utc == known_expiry
    ));
    let expired_token = opaque_token(4);
    let error = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(
            expired_token.clone(),
            Some(chrono::Utc::now() + chrono::Duration::seconds(1)),
        )
        .unwrap(),
        margin,
    )
    .unwrap_err();
    Python::attach(|py| {
        assert!(error.is_instance_of::<crate::async_errors::OperationalError>(py));
        assert_eq!(
            error
                .value(py)
                .getattr("pool_reason")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "TokenExpired"
        );
    });
    assert!(!error.to_string().contains(&expired_token));
}

#[test]
fn exact_token_key_partitions_every_admitted_physical_setting() {
    let margin = Duration::ZERO;
    let token = opaque_token(5);
    let baseline = prepare_exact_token_connection(
        exact_context(),
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        margin,
    )
    .unwrap();
    let cases: Vec<ContextMutation> = vec![
        ("data_source", |context| {
            context.data_source = "tcp:other.example,1433".into()
        }),
        ("failover_partner", |context| {
            context.failover_partner = "tcp:partner.example,1433".into()
        }),
        ("database", |context| {
            context.database = "CaseSensitiveDatabase".into()
        }),
        ("application_name", |context| {
            context.application_name = "CaseSensitiveApplication".into()
        }),
        ("application_intent", |context| {
            context.application_intent = ApplicationIntent::ReadOnly
        }),
        ("language", |context| context.language = "British".into()),
        ("workstation_id", |context| {
            context.workstation_id = "different-workstation".into()
        }),
        ("server_spn", |context| {
            context.server_spn = Some("MSSQLSvc/other.example:1433".into())
        }),
        ("login_server_name", |context| {
            context.login_server_name = Some("other.example".into())
        }),
        ("encryption", |context| {
            context.encryption_options.mode = EncryptionSetting::PreferOff
        }),
        ("trust_server_certificate", |context| {
            context.encryption_options.trust_server_certificate = true
        }),
        ("host_name_in_certificate", |context| {
            context.encryption_options.host_name_in_cert = Some("other.example".into())
        }),
        ("server_certificate", |context| {
            context.encryption_options.server_certificate = Some("certificate.pem".into())
        }),
        ("packet_size", |context| context.packet_size = 4096),
        ("ip_address_preference", |context| {
            context.ipaddress_preference = IPAddressPreference::IPv6First
        }),
        ("keep_alive", |context| context.keep_alive_in_ms = 31_000),
        ("keep_alive_interval", |context| {
            context.keep_alive_interval_in_ms = 2_000
        }),
        ("connect_timeout", |context| context.connect_timeout = 16),
        ("login_timeout", |context| context.login_timeout = Some(17)),
        ("connect_retry_interval", |context| {
            context.connect_retry_interval = 11
        }),
        ("liveness_check_interval", |context| {
            context.liveness_check_interval = Duration::from_secs(1)
        }),
        ("ssrp_timeout", |context| context.ssrp_timeout_ms = 2_000),
        ("library_name", |context| {
            context.library_name = "different-library".into()
        }),
        ("driver_version", |context| {
            context.driver_version =
                mssql_tds::connection::client_context::DriverVersion::new(9, 8, 7)
        }),
        ("user_agent_library", |context| {
            context.user_agent.library_name = "different-user-agent".into()
        }),
        ("user_agent_version", |context| {
            context.user_agent.driver_version = "9.8.7".into()
        }),
        ("user_agent_runtime", |context| {
            context.user_agent.runtime = "different-runtime".into()
        }),
        ("user_agent_application_id", |context| {
            context.user_agent.application_id = 1
        }),
        ("user_agent_driver_properties", |context| {
            context.user_agent.driver_properties = 1
        }),
    ];
    for (field, mutate) in cases {
        let mut context = exact_context();
        mutate(&mut context);
        let changed = prepare_exact_token_connection(
            context,
            ResolvedAccessToken::new(token.clone(), None).unwrap(),
            margin,
        )
        .unwrap();
        assert_ne!(baseline.key, changed.key, "{field}");
    }
    let mut enabled = exact_context();
    enabled.multi_subnet_failover = Some(true);
    let enabled = prepare_exact_token_connection(
        enabled,
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        margin,
    )
    .unwrap();
    let mut disabled = exact_context();
    disabled.multi_subnet_failover = Some(false);
    let disabled = prepare_exact_token_connection(
        disabled,
        ResolvedAccessToken::new(token, None).unwrap(),
        margin,
    )
    .unwrap();
    assert_ne!(enabled.key, disabled.key, "multi_subnet_failover");
}

#[test]
fn exact_token_key_partitions_liveness_check_interval() {
    let token = opaque_token(5);
    let prepare = |interval| {
        let mut context = exact_context();
        context.liveness_check_interval = interval;
        prepare_exact_token_connection(
            context,
            ResolvedAccessToken::new(token.clone(), None).unwrap(),
            Duration::ZERO,
        )
        .unwrap()
    };
    let probing = prepare(Duration::ZERO);
    let skipping = prepare(Duration::from_secs(1));
    assert_ne!(probing.key, skipping.key);
    assert_eq!(skipping.key, prepare(Duration::from_secs(1)).key);
    let (_, spec) = skipping.into_parts();
    assert_eq!(
        spec.context().liveness_check_interval,
        Duration::from_secs(1)
    );
}

struct NeverSecurityContextProvider;

impl mssql_tds::security::SecurityContextProvider for NeverSecurityContextProvider {
    fn create_context(
        &self,
        _: &mssql_tds::security::IntegratedAuthConfig,
        _: &str,
        _: u16,
    ) -> Result<Box<dyn mssql_tds::security::SecurityContext>, mssql_tds::security::SecurityError>
    {
        unreachable!()
    }
}

#[derive(Clone)]
struct NeverTokenFactory;

#[async_trait::async_trait]
impl mssql_tds::connection::client_context::EntraIdTokenFactory for NeverTokenFactory {
    async fn create_token(
        &self,
        _: String,
        _: String,
        _: TdsAuthenticationMethod,
    ) -> mssql_tds::core::TdsResult<Vec<u8>> {
        unreachable!()
    }
}

#[test]
fn exact_token_preparation_rejects_unfingerprinted_physical_features() {
    use mssql_tds::connection::client_context::{ColumnEncryptionSetting, VectorVersion};
    use mssql_tds::token::data_classification::DataClassificationVersion;

    let token = opaque_token(6);
    let cases: Vec<ContextMutation> = vec![
        ("access_token", |context| {
            context.access_token = Some("already-installed".into())
        }),
        ("attach_db_file", |context| {
            context.attach_db_file = "database.mdf".into()
        }),
        ("auth_method_map", |context| {
            context.auth_method_map.insert(
                TdsAuthenticationMethod::ActiveDirectoryTokenCredential,
                Box::new(NeverTokenFactory),
            );
        }),
        ("change_password", |context| {
            context.change_password = "changed".into()
        }),
        ("column_encryption", |context| {
            context.column_encryption_setting = ColumnEncryptionSetting::Enabled
        }),
        ("enlist", |context| context.enlist = true),
        ("integrated_fallback", |context| {
            context.entra_integrated_sspi_fallback = true
        }),
        ("mars", |context| context.mars_enabled = true),
        ("new_password", |context| {
            context.new_password = "changed".into()
        }),
        ("password", |context| context.password = "changed".into()),
        ("pooling", |context| context.pooling = true),
        ("replication", |context| context.replication = true),
        ("data_classification", |context| {
            context.requested_data_classification_version =
                Some(DataClassificationVersion::Version1)
        }),
        ("security_context_provider", |context| {
            context.security_context_provider = Some(Arc::new(NeverSecurityContextProvider))
        }),
        ("user_instance", |context| context.user_instance = true),
        ("user_name", |context| context.user_name = "changed".into()),
        ("vector_version", |context| {
            context.vector_version = VectorVersion::V1
        }),
    ];
    for (field, mutate) in cases {
        let mut context = exact_context();
        mutate(&mut context);
        let error = prepare_exact_token_connection(
            context,
            ResolvedAccessToken::new(token.clone(), None).unwrap(),
            Duration::ZERO,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), invalid_options().to_string(), "{field}");
        assert!(!error.to_string().contains(&token), "{field}");
    }
}

#[test]
fn exact_token_preparation_rejects_transparent_recovery() {
    let token = opaque_token(7);
    let error = prepare_exact_token_connection(
        ClientContext::with_data_source("tcp:localhost,1433"),
        ResolvedAccessToken::new(token.clone(), None).unwrap(),
        Duration::ZERO,
    )
    .unwrap_err();
    assert_eq!(error.to_string(), invalid_options().to_string());
    assert!(!error.to_string().contains(&token));
}

// Hex letters make the uppercase spelling a real normalization case.
const CLIENT_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
const SYSTEM_PRINCIPAL_ID: &str = "abcdefab-1234-4abc-8def-abcdefabcdef";
const OTHER_SYSTEM_PRINCIPAL_ID: &str = "fedcbafe-4321-4cba-8fed-fedcbafedcba";

fn identity_options(py: Python<'_>) -> Bound<'_, PyDict> {
    [
        ("server", "tcp:localhost,1433"),
        ("authentication", "ActiveDirectoryMSI"),
        ("user_name", CLIENT_ID),
        ("multi_subnet_failover", "No"),
    ]
    .into_py_dict(py)
    .unwrap()
}

fn prepared_identity(options: &Bound<'_, PyDict>, tenant: &str) -> PreparedSqlConnection {
    prepare_connection(options, None, Some(tenant), None).unwrap()
}

fn prepared_system_identity(
    options: &Bound<'_, PyDict>,
    tenant: &str,
    principal_id: &str,
) -> PreparedSqlConnection {
    prepare_connection(options, None, Some(tenant), Some(principal_id)).unwrap()
}

fn system_identity_options(py: Python<'_>) -> Bound<'_, PyDict> {
    let options = identity_options(py);
    options.del_item("user_name").unwrap();
    options
}

#[test]
fn system_assigned_identity_is_tenant_keyed_and_distinct_from_user_assigned() {
    Python::attach(|py| {
        let first = prepared_system_identity(
            &system_identity_options(py),
            "tenant.example",
            SYSTEM_PRINCIPAL_ID,
        );
        assert_eq!(first.spec.entra_tenant(), Some("tenant.example"));
        assert_eq!(
            first.spec.managed_identity_principal_id(),
            Some(SYSTEM_PRINCIPAL_ID)
        );
        assert!(first.spec.context().user_name.is_empty());
        assert_eq!(
            first.spec.context().tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryManagedIdentity
        );
        let upper_principal_id = SYSTEM_PRINCIPAL_ID.to_ascii_uppercase();
        assert_ne!(upper_principal_id, SYSTEM_PRINCIPAL_ID);
        let preferred = prepare_connection(
            &system_identity_options(py),
            Some("TENANT.EXAMPLE"),
            None,
            Some(&upper_principal_id),
        )
        .unwrap();
        assert_eq!(first.key, preferred.key);
        assert_eq!(first.spec.expected_auth(), preferred.spec.expected_auth());

        let equivalent = prepared_system_identity(
            &system_identity_options(py),
            "TENANT.EXAMPLE",
            &SYSTEM_PRINCIPAL_ID.to_ascii_uppercase(),
        );
        assert_eq!(first.key, equivalent.key);
        assert_eq!(first.spec.expected_auth(), equivalent.spec.expected_auth());

        for changed in [
            prepared_system_identity(
                &system_identity_options(py),
                "other.example",
                SYSTEM_PRINCIPAL_ID,
            ),
            prepared_system_identity(
                &system_identity_options(py),
                "tenant.example",
                OTHER_SYSTEM_PRINCIPAL_ID,
            ),
            prepared_identity(&identity_options(py), "tenant.example"),
        ] {
            assert_ne!(first.key, changed.key);
            assert_ne!(first.spec.expected_auth(), changed.spec.expected_auth());
        }

        let secret = system_identity_options(py);
        secret.set_item("password", "client-secret").unwrap();
        assert!(
            prepare_connection(
                &secret,
                None,
                Some("tenant.example"),
                Some(SYSTEM_PRINCIPAL_ID),
            )
            .is_err()
        );
    });
}

#[test]
fn managed_identity_binding_partitions_tenant_selector_and_mode_before_lookup() {
    Python::attach(|py| {
        let first = prepared_identity(&identity_options(py), "tenant.example");
        assert_eq!(first.spec.entra_tenant(), Some("tenant.example"));
        assert_eq!(
            first.spec.context().tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryManagedIdentity
        );
        let preferred =
            prepare_connection(&identity_options(py), Some("TENANT.EXAMPLE"), None, None).unwrap();
        assert_eq!(first.key, preferred.key);
        assert_eq!(first.spec.expected_auth(), preferred.spec.expected_auth());

        let other_client = identity_options(py);
        other_client
            .set_item("user_name", "21111111-2222-3333-4444-555555555555")
            .unwrap();
        let sql = options(py);
        sql.set_item("user_name", CLIENT_ID).unwrap();
        sql.set_item("password", "").unwrap();
        for changed in [
            prepared_identity(&identity_options(py), "other.example"),
            prepared_identity(&other_client, "tenant.example"),
            prepared(&sql),
        ] {
            assert_ne!(first.key, changed.key);
            assert_ne!(first.spec.expected_auth(), changed.spec.expected_auth());
        }

        // Equivalent tenant/selector spellings share the configured identity.
        let upper = identity_options(py);
        assert_ne!(CLIENT_ID.to_ascii_uppercase(), CLIENT_ID);
        upper
            .set_item("user_name", CLIENT_ID.to_ascii_uppercase())
            .unwrap();
        let equivalent = prepared_identity(&upper, "TENANT.EXAMPLE");
        assert_eq!(first.key, equivalent.key);
        assert_eq!(first.spec.expected_auth(), equivalent.spec.expected_auth());
        assert_eq!(equivalent.spec.context().user_name, CLIENT_ID);
    });
}

#[test]
fn managed_identity_requires_trusted_tenant_explicit_selector_and_no_secret() {
    Python::attach(|py| {
        assert!(prepare_sql_connection(&identity_options(py)).is_err());
        for tenant in [
            "",
            "common",
            "Organizations",
            "consumers",
            "a/b",
            "tenant?x",
        ] {
            assert!(
                prepare_connection(&identity_options(py), None, Some(tenant), None).is_err(),
                "{tenant}"
            );
        }
        for (field, value) in [
            ("user_name", "not-a-uuid"),
            ("user_name", "00000000-0000-0000-0000-000000000000"),
            ("password", "client-secret"),
            ("authentication", "ActiveDirectoryDefault"),
            ("authentication", "ActiveDirectoryServicePrincipal"),
        ] {
            let input = identity_options(py);
            input.set_item(field, value).unwrap();
            let error = prepare_connection(&input, None, Some("tenant.example"), None).unwrap_err();
            assert!(error.is_instance_of::<PyValueError>(py), "{field}={value}");
            assert!(!error.to_string().contains(value) || value.is_empty());
        }
        let sql = options(py);
        assert!(prepare_connection(&sql, None, Some("tenant.example"), None).is_err());

        let system = system_identity_options(py);
        for principal_id in [
            None,
            Some("not-a-uuid"),
            Some("00000000-0000-0000-0000-000000000000"),
        ] {
            assert!(
                prepare_connection(&system, None, Some("tenant.example"), principal_id).is_err(),
                "{principal_id:?}"
            );
        }
        assert!(
            prepare_connection(
                &identity_options(py),
                None,
                Some("tenant.example"),
                Some(SYSTEM_PRINCIPAL_ID)
            )
            .is_err()
        );
        assert!(
            prepare_connection(
                &identity_options(py),
                Some("tenant.example"),
                Some("tenant.example"),
                None,
            )
            .is_err()
        );
        assert!(prepare_connection(&system, None, None, Some(SYSTEM_PRINCIPAL_ID)).is_err());
    });
}

#[test]
fn managed_identity_physical_options_still_partition() {
    Python::attach(|py| {
        let first = prepared_identity(&identity_options(py), "tenant.example");
        for (field, value) in [
            ("server", "tcp:localhost,1434"),
            ("database", "CaseSensitiveDatabase"),
            ("encryption", "Optional"),
            ("host_name_in_certificate", "localhost"),
        ] {
            let input = identity_options(py);
            input.set_item(field, value).unwrap();
            assert_ne!(
                first.key,
                prepared_identity(&input, "tenant.example").key,
                "{field}"
            );
        }
    });
}

fn provider_options(py: Python<'_>) -> Bound<'_, PyDict> {
    let options = [
        ("server", "tcp:localhost,1433"),
        ("database", "master"),
        ("multi_subnet_failover", "No"),
    ]
    .into_py_dict(py)
    .unwrap();
    options.set_item("connect_retry_count", 0).unwrap();
    options
}

fn provider_key(options: &Bound<'_, PyDict>, token: &str) -> PoolKey {
    prepare_exact_token_connection(
        prepare_exact_token_context(options).unwrap(),
        ResolvedAccessToken::new(token.into(), None).unwrap(),
        Duration::ZERO,
    )
    .unwrap()
    .key
}

#[test]
fn provider_context_admits_only_provider_owned_authentication() {
    Python::attach(|py| {
        let context = prepare_exact_token_context(&provider_options(py)).unwrap();
        assert_eq!(
            context.tds_authentication_method,
            TdsAuthenticationMethod::Password
        );
        assert!(context.access_token.is_none());
        assert!(context.user_name.is_empty() && context.password.is_empty());

        let explicit_no = provider_options(py);
        explicit_no.set_item("trusted_connection", "No").unwrap();
        assert!(prepare_exact_token_context(&explicit_no).is_ok());

        for (field, value) in [
            ("authentication", "ActiveDirectoryMSI"),
            ("authentication", "ActiveDirectoryDefault"),
            ("authentication", "SqlPassword"),
            ("user_name", "user"),
            ("password", "dummy-password"),
            ("trusted_connection", "Yes"),
            ("encryption", "bogus"),
            ("server", ""),
            ("unsupported", "value"),
        ] {
            let input = provider_options(py);
            input.set_item(field, value).unwrap();
            let error = prepare_exact_token_context(&input).err().unwrap();
            assert!(
                error.is_instance_of::<PyValueError>(py),
                "{field}={value}: {error}"
            );
        }
        for (field, value) in [("connect_retry_count", 1), ("connect_retry_interval", 0)] {
            let input = provider_options(py);
            input.set_item(field, value).unwrap();
            assert!(prepare_exact_token_context(&input).is_err(), "{field}");
        }
    });
}

const SERVICE_PRINCIPAL_ID: &str = "3aaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn service_principal_options(py: Python<'_>) -> Bound<'_, PyDict> {
    [
        ("server", "tcp:localhost,1433"),
        ("authentication", "ActiveDirectoryServicePrincipal"),
        ("user_name", SERVICE_PRINCIPAL_ID),
        ("password", "credential-version-a"),
        ("multi_subnet_failover", "No"),
    ]
    .into_py_dict(py)
    .unwrap()
}

fn prepared_service_principal(options: &Bound<'_, PyDict>, tenant: &str) -> PreparedSqlConnection {
    prepare_connection(options, Some(tenant), None, None).unwrap()
}

#[test]
fn service_principal_key_and_binding_partition_identity_and_credential() {
    Python::attach(|py| {
        let baseline = prepared_service_principal(&service_principal_options(py), "tenant.example");
        let same = prepared_service_principal(&service_principal_options(py), "tenant.example");
        assert_eq!(baseline.key, same.key);
        assert_eq!(baseline.spec.expected_auth(), same.spec.expected_auth());
        assert_eq!(baseline.spec.entra_tenant(), Some("tenant.example"));
        assert_eq!(
            baseline.spec.context().tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryServicePrincipal
        );

        let upper = service_principal_options(py);
        let upper_client_id = SERVICE_PRINCIPAL_ID.to_ascii_uppercase();
        assert_ne!(upper_client_id, SERVICE_PRINCIPAL_ID);
        upper.set_item("user_name", upper_client_id).unwrap();
        let equivalent = prepared_service_principal(&upper, "TENANT.EXAMPLE");
        assert_eq!(baseline.key, equivalent.key);
        assert_eq!(
            baseline.spec.expected_auth(),
            equivalent.spec.expected_auth()
        );
        assert_eq!(equivalent.spec.context().user_name, SERVICE_PRINCIPAL_ID);

        let other_client = service_principal_options(py);
        other_client
            .set_item("user_name", "41111111-2222-4333-8444-555555555555")
            .unwrap();
        let rotated = service_principal_options(py);
        rotated
            .set_item("password", "credential-version-b")
            .unwrap();
        for changed in [
            prepared_service_principal(&service_principal_options(py), "other.example"),
            prepared_service_principal(&other_client, "tenant.example"),
            prepared_service_principal(&rotated, "tenant.example"),
            prepared_identity(&identity_options(py), "tenant.example"),
            prepared_system_identity(
                &system_identity_options(py),
                "tenant.example",
                SYSTEM_PRINCIPAL_ID,
            ),
        ] {
            assert_ne!(baseline.key, changed.key);
            assert_ne!(baseline.spec.expected_auth(), changed.spec.expected_auth());
        }
    });
}

#[test]
fn service_principal_requires_prepared_client_secret_configuration() {
    Python::attach(|py| {
        assert!(prepare_sql_connection(&service_principal_options(py)).is_err());
        for tenant in [
            "",
            "common",
            "Organizations",
            "consumers",
            "a/b",
            "tenant?x",
        ] {
            assert!(
                prepare_connection(&service_principal_options(py), Some(tenant), None, None)
                    .is_err(),
                "{tenant}"
            );
        }
        for (field, value) in [
            ("user_name", ""),
            ("user_name", "not-a-uuid"),
            ("user_name", "00000000-0000-0000-0000-000000000000"),
            ("password", ""),
            ("authentication", "ActiveDirectoryDefault"),
            ("authentication", "ActiveDirectoryMSI"),
        ] {
            let input = service_principal_options(py);
            input.set_item(field, value).unwrap();
            assert!(
                prepare_connection(&input, Some("tenant.example"), None, None).is_err(),
                "{field}"
            );
        }
        assert!(
            prepare_connection(
                &service_principal_options(py),
                None,
                Some("tenant.example"),
                None,
            )
            .is_err()
        );
        assert!(
            prepare_connection(
                &service_principal_options(py),
                Some("tenant.example"),
                Some("tenant.example"),
                None,
            )
            .is_err()
        );
        assert!(
            prepare_connection(
                &service_principal_options(py),
                Some("tenant.example"),
                None,
                Some(SYSTEM_PRINCIPAL_ID),
            )
            .is_err()
        );
        let certificate = service_principal_options(py);
        certificate
            .set_item("client_certificate", "credential.pem")
            .unwrap();
        assert!(prepare_connection(&certificate, Some("tenant.example"), None, None).is_err());
    });
}

#[test]
fn provider_context_keys_match_equivalent_options_and_partition_tokens() {
    Python::attach(|py| {
        let token = opaque_token(7);
        let first = provider_key(&provider_options(py), &token);
        let reordered = [("multi_subnet_failover", "No"), ("database", "master")]
            .into_py_dict(py)
            .unwrap();
        reordered.set_item("connect_retry_count", 0).unwrap();
        reordered.set_item("server", "tcp:localhost,1433").unwrap();
        assert_eq!(first, provider_key(&reordered, &token));
        assert_ne!(first, provider_key(&provider_options(py), &opaque_token(8)));
        let database = provider_options(py);
        database.set_item("database", "other").unwrap();
        assert_ne!(first, provider_key(&database, &token));
    });
}

#[test]
fn service_principal_secret_is_redacted_from_diagnostics() {
    Python::attach(|py| {
        let input = service_principal_options(py);
        input
            .set_item("password", "unique-service-credential")
            .unwrap();
        let prepared = prepared_service_principal(&input, "tenant.example");
        let (key, spec) = prepared.into_parts();
        for diagnostic in [format!("{key:?}"), format!("{:?}", spec.expected_auth())] {
            assert!(!diagnostic.contains("unique-service-credential"));
        }

        input
            .set_item("unknown", "unique-service-credential")
            .unwrap();
        let error = prepare_connection(&input, Some("tenant.example"), None, None).unwrap_err();
        for diagnostic in [error.to_string(), format!("{error:?}")] {
            assert!(!diagnostic.contains("unique-service-credential"));
        }
    });
}

const DEFAULT_TENANT: &str = "tenant.example";

fn default_options(py: Python<'_>) -> Bound<'_, PyDict> {
    let options = [
        ("server", "tcp:localhost,1433"),
        ("database", "master"),
        ("authentication", "ActiveDirectoryDefault"),
        ("multi_subnet_failover", "No"),
    ]
    .into_py_dict(py)
    .unwrap();
    options.set_item("connect_retry_count", 0).unwrap();
    options
}

fn default_context(options: &Bound<'_, PyDict>, tenant: &str) -> ExactTokenContext {
    prepare_default_credential_context(options, Some(tenant), None, None)
        .unwrap()
        .unwrap()
}

fn default_prepared(
    options: &Bound<'_, PyDict>,
    tenant: &str,
    token: &str,
) -> PreparedSqlConnection {
    let expires_on = chrono::Utc::now() + chrono::Duration::hours(1);
    prepare_exact_token_connection(
        default_context(options, tenant),
        ResolvedAccessToken::new(token.into(), Some(expires_on)).unwrap(),
        Duration::from_secs(30),
    )
    .unwrap()
}

#[test]
fn default_credential_context_selects_only_default_with_a_trusted_tenant() {
    Python::attach(|py| {
        let context = default_context(&default_options(py), "Tenant.Example");
        assert_eq!(context.default_credential_tenant(), Some(DEFAULT_TENANT));
        assert_eq!(
            context.context.tds_authentication_method,
            TdsAuthenticationMethod::ActiveDirectoryDefault
        );
        assert!(context.context.access_token.is_none());
        assert_eq!(format!("{context:?}"), "ExactTokenContext([REDACTED])");

        // Other modes keep their existing preparation path.
        for other in [options(py), identity_options(py), provider_options(py)] {
            assert!(
                prepare_default_credential_context(&other, None, None, None)
                    .unwrap()
                    .is_none()
            );
        }
        // Without the private pool path, Default never reaches stable keying.
        assert!(
            prepare_connection(&default_options(py), Some(DEFAULT_TENANT), None, None).is_err()
        );
    });
}

#[test]
fn default_credential_context_rejects_untrusted_tenants_and_other_sources() {
    Python::attach(|py| {
        let rejected = |options: &Bound<'_, PyDict>,
                        tenant: Option<&str>,
                        mi_tenant: Option<&str>,
                        principal: Option<&str>| {
            let error = prepare_default_credential_context(options, tenant, mi_tenant, principal)
                .err()
                .unwrap();
            assert!(error.is_instance_of::<PyValueError>(py), "{error}");
        };
        for tenant in [
            None,
            Some(""),
            Some("common"),
            Some("Organizations"),
            Some("CONSUMERS"),
            Some("a/b"),
            Some("tenant?x"),
            Some("tenant example"),
        ] {
            rejected(&default_options(py), tenant, None, None);
        }
        rejected(&default_options(py), None, Some(DEFAULT_TENANT), None);
        rejected(
            &default_options(py),
            Some(DEFAULT_TENANT),
            Some(DEFAULT_TENANT),
            None,
        );
        rejected(
            &default_options(py),
            Some(DEFAULT_TENANT),
            None,
            Some(SYSTEM_PRINCIPAL_ID),
        );
        for (field, value) in [
            ("user_name", "11111111-2222-3333-4444-555555555555"),
            ("password", "default-credential-password"),
            ("access_token", "raw-token"),
            ("unsupported", "value"),
            ("encryption", "bogus"),
        ] {
            let input = default_options(py);
            input.set_item(field, value).unwrap();
            rejected(&input, Some(DEFAULT_TENANT), None, None);
        }
        for (field, value) in [("connect_retry_count", 1), ("connect_retry_interval", 0)] {
            let input = default_options(py);
            input.set_item(field, value).unwrap();
            rejected(&input, Some(DEFAULT_TENANT), None, None);
        }
        let omitted_retry = default_options(py);
        omitted_retry.del_item("connect_retry_count").unwrap();
        rejected(&omitted_retry, Some(DEFAULT_TENANT), None, None);
    });
}

#[test]
fn default_credential_keys_follow_the_exact_token_never_a_stable_principal() {
    Python::attach(|py| {
        let first_token = opaque_token(10);
        let first = default_prepared(&default_options(py), DEFAULT_TENANT, &first_token);
        let same = default_prepared(&default_options(py), "TENANT.EXAMPLE", &first_token);
        assert_eq!(first.key, same.key);
        assert_eq!(first.spec.expected_auth(), same.spec.expected_auth());
        assert!(
            first
                .spec
                .context()
                .access_token
                .as_ref()
                .is_some_and(|actual| actual.as_bytes() == first_token.as_bytes())
        );
        assert_eq!(
            first.spec.context().tds_authentication_method,
            TdsAuthenticationMethod::AccessToken
        );
        assert!(first.spec.entra_tenant().is_none());
        assert!(matches!(
            first.spec.exact_token_expiry(),
            Some(TokenExpiry::Known(_))
        ));

        // The same configuration and tenant can resolve another identity.
        let rotated = default_prepared(&default_options(py), DEFAULT_TENANT, &opaque_token(11));
        assert_ne!(first.key, rotated.key);
        assert_ne!(first.spec.expected_auth(), rotated.spec.expected_auth());

        // Source and tenant separate families but never merge identities.
        let other_tenant = default_prepared(&default_options(py), "other.example", &first_token);
        assert_ne!(first.key, other_tenant.key);
        let provider = prepare_exact_token_connection(
            prepare_exact_token_context(&provider_options(py)).unwrap(),
            ResolvedAccessToken::new(
                first_token.clone(),
                Some(chrono::Utc::now() + chrono::Duration::hours(1)),
            )
            .unwrap(),
            Duration::from_secs(30),
        )
        .unwrap();
        assert_ne!(first.key, provider.key);

        // Rotation retires only within a family, so compare families directly:
        // whole-key inequality also holds when only the token binding differs.
        let family = |key: &PoolKey| key.exact_token_family().unwrap().to_vec();
        assert_eq!(family(&first.key), family(&same.key));
        assert_eq!(family(&first.key), family(&rotated.key));
        let other_rotated =
            default_prepared(&default_options(py), "other.example", &opaque_token(11));
        assert_eq!(family(&other_tenant.key), family(&other_rotated.key));
        assert_ne!(family(&first.key), family(&other_tenant.key));
        assert_ne!(family(&first.key), family(&provider.key));
        assert_ne!(family(&other_tenant.key), family(&provider.key));

        let database = default_options(py);
        database.set_item("database", "other").unwrap();
        assert_ne!(
            first.key,
            default_prepared(&database, DEFAULT_TENANT, &first_token).key
        );
        for diagnostic in [
            format!("{first:?}"),
            format!("{:?}", first.key),
            format!("{:?}", first.spec.expected_auth()),
        ] {
            assert!(!diagnostic.contains(&first_token));
            assert!(!diagnostic.contains(DEFAULT_TENANT));
        }
    });
}

#[test]
fn default_credential_token_inside_the_refresh_margin_fails_closed() {
    Python::attach(|py| {
        let token = opaque_token(12);
        let error = prepare_exact_token_connection(
            default_context(&default_options(py), DEFAULT_TENANT),
            ResolvedAccessToken::new(
                token.clone(),
                Some(chrono::Utc::now() + chrono::Duration::seconds(10)),
            )
            .unwrap(),
            Duration::from_secs(300),
        )
        .unwrap_err();
        assert_eq!(
            error
                .value(py)
                .getattr("pool_reason")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "TokenExpired"
        );
        assert!(!error.to_string().contains(&token));
    });
}
