// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import test from 'ava';
import { setTimeout as delay } from 'node:timers/promises';
import { Request, SqlJsConnection, SqlJsRequest } from '../../dist/index.js';
import { MarsRequest } from '../../dist/generated/index.js';

test('MARS NAPI and TypeScript surfaces are exported', (t) => {
  t.is(typeof MarsRequest, 'function');
  t.is(typeof SqlJsRequest, 'function');
  t.is(typeof SqlJsConnection.prototype.isMarsEnabled, 'function');
  t.is(typeof SqlJsConnection.prototype.createRequest, 'function');
});

test('Request routes concurrent MARS queries to independent SqlJsRequest handles and closes them', async (t) => {
  let created = 0;
  let closed = 0;
  let inFlight = 0;
  let maxConcurrent = 0;

  const fakeConnection = {
    isMarsEnabled: () => true,
    getEncoding: () => 'utf-8',
    createRequest: async () => {
      created += 1;
      return {
        queryRaw: async () => {
          inFlight += 1;
          maxConcurrent = Math.max(maxConcurrent, inFlight);
          await delay(25);
          inFlight -= 1;
          return [];
        },
        close: async () => {
          closed += 1;
        },
      };
    },
  };

  const r1 = new Request(fakeConnection);
  const r2 = new Request(fakeConnection);
  const [res1, res2] = await Promise.all([
    r1.query('SELECT 1'),
    r2.query('SELECT 2'),
  ]);

  t.is(created, 2);
  t.is(closed, 2);
  t.is(maxConcurrent, 2);
  t.deepEqual(res1.IRecordSets, []);
  t.deepEqual(res2.IRecordSets, []);
});
