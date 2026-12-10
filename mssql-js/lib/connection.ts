// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import { codepageByLanguageId, codepageBySortId, Encoding } from './codepages';
import { tdsToJsTransformers } from './datatypes';
import { JsSqlDataTypes } from './datatypes/enums';
import {
  connect,
  Connection,
  ChunkResult,
  JsClientContext,
  MarsRequest,
  Metadata,
  NapiDecimalParts,
  NapiF64,
  NapiIsolationLevel,
  NapiSqlDateTime,
  NapiSqlDateTime2,
  NapiSqlDateTimeOffset,
  NapiSqlMoney,
  NapiSqlTime,
  OutputParams,
  Parameter,
} from './generated';
import { IsolationLevel } from './transactions';

export interface QueryExecutor {
  execute(query: string, params?: Array<Parameter>): Promise<void>;
  executeProc(
    storedProcName: string,
    namedParams: Array<Parameter>,
  ): Promise<void>;
  nextResultSet(): Promise<boolean>;
  closeQuery(): Promise<void>;
  queryRaw(query: string): Promise<Buffer[]>;
  fetchChunk(byteBudget: number): Promise<ChunkResult | null>;
  getReturnValues(): Promise<Array<OutputParams> | null>;
}

/**
 * Concurrent MARS request wrapper bound to a `SqlJsConnection`.
 */
export class SqlJsRequest implements QueryExecutor {
  constructor(private internal_request: MarsRequest) {}

  async execute(query: string, params?: Array<Parameter>): Promise<void> {
    if (params && params.length > 0) {
      return this.internal_request.executeWithParams(query, params);
    } else {
      return this.internal_request.execute(query);
    }
  }

  async executeProc(
    storedProcName: string,
    namedParams: Array<Parameter>,
  ): Promise<void> {
    return this.internal_request.executeProc(storedProcName, namedParams);
  }

  async nextResultSet(): Promise<boolean> {
    return this.internal_request.nextResultSet();
  }

  async closeQuery(): Promise<void> {
    return this.internal_request.closeQuery();
  }

  async close(): Promise<void> {
    return this.internal_request.close();
  }

  async queryRaw(query: string): Promise<Buffer[]> {
    return this.internal_request.queryRaw(query);
  }

  async fetchChunk(byteBudget: number): Promise<ChunkResult | null> {
    return this.internal_request.fetchChunk(byteBudget);
  }

  async getReturnValues(): Promise<Array<OutputParams> | null> {
    return this.internal_request.getReturnValues();
  }
}

export async function create_connection(
  context: JsClientContext,
): Promise<SqlJsConnection> {
  const internal_connection = await connect(context);
  return new SqlJsConnection(internal_connection);
}

export class SqlJsConnection implements QueryExecutor {
  constructor(private internal_connection: Connection) {
    this.internal_connection = internal_connection;
  }

  isMarsEnabled(): boolean {
    return this.internal_connection.isMarsEnabled();
  }

  /**
   * Creates a MARS request on a session of its own. When a connection that
   * broke while idle is recovered, the driver revokes every request created
   * before the recovery except the one whose command recovered it. A revoked
   * request refuses its commands before sending them, with an error whose
   * message starts with `MARS request revoked: `; create a new request.
   * `Request` runs such a command once more on a new request itself.
   */
  async createRequest(): Promise<SqlJsRequest> {
    const internal_request = await this.internal_connection.createRequest();
    return new SqlJsRequest(internal_request);
  }

  /**
   * Runs a query on a MARS request of its own and closes the request, as
   * `createRequest()` followed by `queryRaw()` and `close()` on it would, in
   * one native call.
   */
  async queryRawOnNewRequest(query: string): Promise<Buffer[]> {
    return this.internal_connection.queryRawOnNewRequest(query);
  }

  /**
   * Begins a transaction with an optional isolation level and name.
   */
  async beginTransaction(
    isolationLevel: IsolationLevel = IsolationLevel.ReadCommitted,
    name?: string,
  ): Promise<void> {
    return this.internal_connection.beginTransaction(
      isolationLevel as unknown as NapiIsolationLevel,
      name,
    );
  }

  /**
   * Commits the current transaction.
   */
  async commitTransaction(): Promise<void> {
    return this.internal_connection.commitTransaction();
  }

  /**
   * Rolls back the current transaction or to a savepoint if a name is provided.
   */
  async rollbackTransaction(name?: string): Promise<void> {
    return this.internal_connection.rollbackTransaction(name);
  }

  /**
   * Creates a savepoint with the given name in the current transaction.
   */
  async saveTransaction(name: string): Promise<void> {
    return this.internal_connection.saveTransaction(name);
  }

  getEncoding(): Encoding {
    let db_collation = this.internal_connection.getCollation();
    let encoding: Encoding = 'utf-8';
    if (db_collation != null) {
      if (db_collation.isUtf8) {
        encoding = 'utf-8';
      } else if (db_collation.sortId !== 0) {
        encoding = codepageBySortId[db_collation.sortId];
      } else {
        encoding = codepageByLanguageId[db_collation.lcidLanguageId];
      }
    } else {
      encoding = 'utf-8';
    }
    return encoding;
  }

  async execute(query: string, params?: Array<Parameter>): Promise<void> {
    if (params && params.length > 0) {
      return this.internal_connection.executeWithParams(query, params);
    } else {
      return this.internal_connection.execute(query);
    }
  }

  async executeProc(
    storedProcName: string,
    namedParams: Array<Parameter>,
  ): Promise<void> {
    return this.internal_connection.executeProc(storedProcName, namedParams);
  }

  async nextResultSet() {
    return this.internal_connection.nextResultSet();
  }

  async close(): Promise<void> {
    return this.internal_connection.close();
  }

  async closeQuery(): Promise<void> {
    return this.internal_connection.closeQuery();
  }

  async queryRaw(query: string): Promise<Buffer[]> {
    return this.internal_connection.queryRaw(query);
  }

  async fetchChunk(byteBudget: number): Promise<ChunkResult | null> {
    return this.internal_connection.fetchChunk(byteBudget);
  }

  async getReturnValues(): Promise<Array<OutputParams> | null> {
    return this.internal_connection.getReturnValues();
  }

  // Transforms the NAPI types to JS types based on the metadata.
  static transform(
    metadata: Metadata,
    row:
      | number
      | bigint
      | boolean
      | Buffer
      | null
      | NapiSqlDateTime
      | NapiSqlTime
      | NapiSqlDateTime2
      | NapiSqlDateTimeOffset
      | NapiSqlMoney
      | NapiDecimalParts
      | string
      | NapiF64,
  ): Row {
    let jsdatatype = metadata.dataType as unknown as JsSqlDataTypes;

    // Use transformer dictionary if available
    const transformer = tdsToJsTransformers[jsdatatype];
    if (transformer) {
      // TDS metadata identifies the corresponding native row variant.
      const transform = transformer as (
        metadata: Metadata,
        value: typeof row,
      ) => Row['rowVal'];
      return {
        metadata,
        rowVal: transform(metadata, row),
      };
    }

    switch (jsdatatype) {
      default:
        return {
          metadata,
          rowVal: null,
        };
    }
  }
}

export interface Row {
  metadata: Metadata;
  rowVal: number | string | boolean | Buffer | null | Date | bigint;
}
