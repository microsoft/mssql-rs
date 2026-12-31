// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use mssql_rs::{Client, IsolationLevel, Result};

async fn explicit_transactions(client: &mut Client) -> Result<()> {
    client.begin_transaction().await?;
    client.commit_transaction().await?;
    client
        .begin_transaction_with_isolation(IsolationLevel::Serializable)
        .await?;
    client.save_transaction("before_update").await?;
    client.save_transaction(String::from("owned")).await?;
    client.rollback_to_savepoint("before_update").await?;
    client.rollback_transaction().await
}

fn main() {
    let _ = explicit_transactions;
}
