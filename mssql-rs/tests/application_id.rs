// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_mock_tds::MockTdsServer;
use mssql_rs::{
    AuthMethod, Client, Config, EncryptionLevel, SQL_REGISTERED_APPLICATION_BCP,
    SQL_REGISTERED_APPLICATION_DYNAMICS, SQL_REGISTERED_APPLICATION_PHP,
    SQL_REGISTERED_APPLICATION_PYTHON, SQL_REGISTERED_APPLICATION_PYTHON_DJANGO,
    SQL_REGISTERED_APPLICATION_PYTHON_SQLALCHEMY, SQL_REGISTERED_APPLICATION_SQLCMD,
    SQL_REGISTERED_APPLICATION_SQLSRV32, SQL_REGISTERED_APPLICATION_SSCM,
    SQL_REGISTERED_APPLICATION_UNKNOWN, TdsManager,
};
use tokio::sync::oneshot;

#[tokio::test]
async fn registered_application_reaches_direct_and_pooled_logins() {
    let server = MockTdsServer::new("127.0.0.1:0")
        .await
        .expect("bind mock server");
    let addr = server.local_addr();
    let connections = server.connection_store();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(server.run_with_shutdown(shutdown_rx));

    let mut config = Config::new();
    config
        .host(addr.ip().to_string())
        .port(addr.port())
        .encryption(EncryptionLevel::Off)
        .authentication(AuthMethod::sql_server("mock", String::new()))
        .application_name("independent name");
    let client = Client::connect(&config).await.expect("direct login");
    let default_agent = connections
        .lock()
        .await
        .get(0)
        .and_then(|login| login.received_user_agent())
        .expect("default login UserAgent");
    assert!(default_agent.ends_with("|0|0"), "{default_agent}");
    drop(client);

    // Expected UserAgent fields are pinned to the msodbcsql.h registry.
    for (index, (id, expected)) in [
        (SQL_REGISTERED_APPLICATION_PYTHON, "1"),
        (SQL_REGISTERED_APPLICATION_PHP, "2"),
        (SQL_REGISTERED_APPLICATION_PYTHON_DJANGO, "3"),
        (SQL_REGISTERED_APPLICATION_SQLCMD, "4"),
        (SQL_REGISTERED_APPLICATION_BCP, "5"),
        (SQL_REGISTERED_APPLICATION_PYTHON_SQLALCHEMY, "6"),
        (SQL_REGISTERED_APPLICATION_SSCM, "7"),
        (SQL_REGISTERED_APPLICATION_DYNAMICS, "8"),
        (SQL_REGISTERED_APPLICATION_SQLSRV32, "9"),
        (u16::MAX, "FFFF"),
        (SQL_REGISTERED_APPLICATION_UNKNOWN, "0"),
    ]
    .into_iter()
    .enumerate()
    {
        config.application_id(id);
        assert_eq!(
            config.to_client_context().application_name,
            "independent name"
        );
        let pool = TdsManager::create_pool(config.clone(), 1).expect("create pool");
        let _client = Box::pin(pool.get()).await.expect("pooled login");
        let agent = connections
            .lock()
            .await
            .get(index as u64 + 1)
            .and_then(|login| login.received_user_agent())
            .expect("pooled login UserAgent");
        let fields: Vec<_> = agent.split('|').collect();
        assert_eq!(fields.len(), 9);
        assert_eq!(fields.get(1), Some(&"MS-MSSQL-RS"));
        assert_eq!(fields.get(7), Some(&expected));
        assert_eq!(fields.get(8), Some(&"0"));
    }

    shutdown_tx.send(()).expect("stop mock server");
    task.await
        .expect("join mock server")
        .expect("mock server ran");
}
