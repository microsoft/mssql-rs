// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import test from 'ava';
import { setTimeout as delay } from 'node:timers/promises';
import { Request, SqlJsConnection, SqlJsRequest } from '../../dist/index.js';
import { TYPES } from '../../dist/datatypes/types.js';
import { MarsRequest } from '../../dist/generated/index.js';

test('MARS NAPI and TypeScript surfaces are exported', (t) => {
  t.is(typeof MarsRequest, 'function');
  t.is(typeof SqlJsRequest, 'function');
  t.is(typeof SqlJsConnection.prototype.isMarsEnabled, 'function');
  t.is(typeof SqlJsConnection.prototype.createRequest, 'function');
});

/** Records how many fake MARS requests run at once. */
function overlapCounter() {
  const counter = { inFlight: 0, max: 0 };
  counter.run = async () => {
    counter.inFlight += 1;
    counter.max = Math.max(counter.max, counter.inFlight);
    await delay(25);
    counter.inFlight -= 1;
  };
  return counter;
}

test('Request runs each concurrent MARS query without parameters on a new request in one call', async (t) => {
  const overlap = overlapCounter();
  const queries = [];
  const fakeConnection = {
    isMarsEnabled: () => true,
    getEncoding: () => 'utf-8',
    queryRawOnNewRequest: async (query) => {
      queries.push(query);
      await overlap.run();
      return [];
    },
    queryRaw: async () => {
      throw new Error('a MARS query must not run on the connection itself');
    },
    createRequest: async () => {
      throw new Error('queryRawOnNewRequest creates and closes the request');
    },
  };

  const [res1, res2] = await Promise.all([
    new Request(fakeConnection).query('SELECT 1'),
    new Request(fakeConnection).query('SELECT 2'),
  ]);

  t.deepEqual(queries.sort(), ['SELECT 1', 'SELECT 2']);
  t.is(overlap.max, 2);
  t.deepEqual(res1.IRecordSets, []);
  t.deepEqual(res2.IRecordSets, []);
});

test('Request routes concurrent parameterized MARS queries to independent SqlJsRequest handles and closes them', async (t) => {
  const overlap = overlapCounter();
  let created = 0;
  let closed = 0;

  const fakeConnection = {
    isMarsEnabled: () => true,
    getEncoding: () => 'utf-8',
    createRequest: async () => {
      created += 1;
      return {
        execute: async (_query, params) => {
          t.is(params.length, 1);
          await overlap.run();
        },
        fetchChunk: async () => null,
        closeQuery: async () => {},
        close: async () => {
          closed += 1;
        },
      };
    },
  };

  const parameterized = (value) => {
    const request = new Request(fakeConnection);
    request.input('@v', TYPES.Int, value);
    return request.query('SELECT @v');
  };
  const [res1, res2] = await Promise.all([parameterized(1), parameterized(2)]);

  t.is(created, 2);
  t.is(closed, 2);
  t.is(overlap.max, 2);
  t.deepEqual(res1.IRecordSets, []);
  t.deepEqual(res2.IRecordSets, []);
});
