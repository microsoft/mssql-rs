// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.
import test from 'ava';

import { createContext } from '../../db.mjs';

import { create_connection, Request } from '../../../dist/index.js';
import { decodeRawResult } from '../../../dist/decode.js';

for (const marsEnabled of [false, true]) {
  test(`ordinary query with negotiated MARS ${marsEnabled}`, async (t) => {
    const conn = await create_connection({
      ...(await createContext()),
      marsEnabled,
    });
    try {
      t.is(conn.isMarsEnabled(), marsEnabled);
      const { IRecordSet, rowCount } = await new Request(conn).query(
        'SELECT n FROM (VALUES (11),(12)) AS a(n) ORDER BY n',
      );
      t.is(rowCount, 2);
      t.deepEqual(
        IRecordSet.map((row) => row.n),
        [11, 12],
      );
    } finally {
      await conn.close();
    }
  });
}

test('MARS preserves unread rows on a sibling request', async (t) => {
  const conn = await create_connection({
    ...(await createContext()),
    marsEnabled: true,
  });
  try {
    t.true(conn.isMarsEnabled());
    const a = await conn.createRequest();
    const b = await conn.createRequest();
    await a.execute(
      'SELECT @@SPID, n FROM (VALUES (11),(12)) AS a(n) ORDER BY n',
    );
    const first = await a.fetchChunk(1);
    const [[spid, value]] = decodeRawResult(first.data).rows;
    t.true(spid > 0);
    t.is(value, 11);
    t.true(first.hasMore);
    await b.execute(
      'SELECT @@SPID, n FROM (VALUES (21),(22)) AS b(n) ORDER BY n',
    );
    t.deepEqual(decodeRawResult((await b.fetchChunk(1)).data).rows, [
      [spid, 21],
    ]);
    await a.close();
    t.deepEqual(decodeRawResult((await b.fetchChunk(1024)).data).rows, [
      [spid, 22],
    ]);
    t.is(await b.nextResultSet(), false);
    await b.close();
  } finally {
    await conn.close();
  }
});

test('a MARS query runs on a request of its own, leaving the connection result unread', async (t) => {
  const conn = await create_connection({
    ...(await createContext()),
    marsEnabled: true,
  });
  try {
    await conn.execute('SELECT n FROM (VALUES (31),(32)) AS c(n) ORDER BY n');
    t.deepEqual(decodeRawResult((await conn.fetchChunk(1)).data).rows, [[31]]);
    const { IRecordSet } = await new Request(conn).query('SELECT 41 AS n');
    t.deepEqual(
      IRecordSet.map((row) => row.n),
      [41],
    );
    t.deepEqual(decodeRawResult((await conn.fetchChunk(1024)).data).rows, [
      [32],
    ]);
    t.is(await conn.nextResultSet(), false);
  } finally {
    await conn.close();
  }
});

test('a failing MARS query rejects with the server error', async (t) => {
  const conn = await create_connection({
    ...(await createContext()),
    marsEnabled: true,
  });
  try {
    const error = await t.throwsAsync(
      new Request(conn).query('SELECT 1/0 AS n'),
    );
    t.regex(error.message, /Divide by zero/);
    const { IRecordSet } = await new Request(conn).query('SELECT 42 AS n');
    t.deepEqual(
      IRecordSet.map((row) => row.n),
      [42],
    );
  } finally {
    await conn.close();
  }
});

test('testing use keyword', async (t) => {
  try {
    const connection = await create_connection(await createContext());
    let create = new Request(connection);
    await create.query("IF DB_ID('demo') IS NULL CREATE DATABASE demo");

    let use = new Request(connection);
    await use.query('USE demo');

    let check = new Request(connection);
    let currentDatabase = await check.query('SELECT DB_NAME()');
    t.assert(currentDatabase.IRecordSet[0][''] === 'demo');
    t.pass('Database created');
  } catch (err) {
    t.log('Query error: ', err);
    t.fail('Use keyword should succeed');
  }
});

test('querying anonymous columns', async (t) => {
  // Example TypeScript test with proper typing
  try {
    const connection = await create_connection(await createContext());
    t.pass('Connection successful');
    let query = 'select 1, 2;';

    let request = new Request(connection);

    let result = await request.query(query);

    t.assert(result.rowCount === 1, 'Expected to fetch 1 row');
    t.assert(
      Array.isArray(result.IRecordSet[0]['']),
      'Expected more than one column to be in an array',
    );
    await connection.close();
    t.pass('Query executed successfully');
  } catch (error) {
    t.log('Connection failed:', error);
    t.fail('Connection should succeed');
  }
});

test('querying more than 2 anonymous columns', async (t) => {
  // Example TypeScript test with proper typing

  try {
    const connection = await create_connection(await createContext());
    t.pass('Connection successful');
    let query = 'select 1, 2, 4, 5;';

    let request = new Request(connection);

    let result = await request.query(query);

    t.assert(result.rowCount === 1, 'Expected to fetch 1 row');
    t.assert(
      result.IRecordSet.columns.length === 1,
      'Expected to have only one unnamed column',
    );
    t.assert(
      Array.isArray(result.IRecordSet[0]['']),
      'Expected more than one column to be in an array',
    );
    await connection.close();
    t.pass('Query executed successfully');
  } catch (error) {
    t.log('Connection failed:', error);
    t.fail('Connection should succeed');
  }
});

test('querying result set with only one anonymous column', async (t) => {
  // Example TypeScript test with proper typing

  try {
    const connection = await create_connection(await createContext());
    t.pass('Connection successful');
    let query = 'select 1, 2; select 10;';

    let request = new Request(connection);

    let result = await request.query(query);

    t.assert(result.rowCount === 2, 'Expected to fetch 2 rows');
    t.assert(
      !Array.isArray(result.IRecordSets[1][0]['']),
      'Expected one unnamed column to be alone',
    );
    await connection.close();
    t.pass('Query executed successfully');
  } catch (error) {
    t.log('Connection failed:', error);
    t.fail('Connection should succeed');
  }
});

test('testing number of columns', async (t) => {
  // Example TypeScript test with proper typing

  try {
    const connection = await create_connection(await createContext());
    t.pass('Connection successful');
    let query =
      'select 1, 2, 3, 4, 5; select 10,  name from sys.columns where object_id = 3;';

    let request = new Request(connection);

    let result = await request.query(query);

    t.assert(result.rowCount === 15, 'Expected to fetch 15 rows');
    t.assert(
      result.IRecordSet.columns.length === 1,
      'Expected to have only one unnamed column',
    );
    t.assert(
      result.IRecordSets[1].columns.length === 2,
      'Expected regular columns to be seperate from unnamed columns',
    );
    await connection.close();
    t.pass('Query executed successfully');
  } catch (error) {
    t.log('Connection failed:', error);
    t.fail('Connection should succeed');
  }
});
