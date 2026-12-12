// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import test from 'ava';
import { setTimeout as delay } from 'node:timers/promises';
import { Request, SqlJsConnection, SqlJsRequest } from '../../dist/index.js';
import { TYPES } from '../../dist/datatypes/types.js';
import {
  MARS_REQUEST_REVOKED,
  MarsRequest,
} from '../../dist/generated/index.js';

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

/** The native error of a command refused because its MARS request was revoked. */
const revoked = () =>
  new Error(
    `${MARS_REQUEST_REVOKED}: Failed to execute query: Usage Error: MARS request handle was revoked`,
  );

test('Request runs a MARS query refused as revoked once more in one native call, and only once', async (t) => {
  for (const refusals of [1, 2]) {
    let calls = 0;
    const fakeConnection = {
      isMarsEnabled: () => true,
      getEncoding: () => 'utf-8',
      queryRawOnNewRequest: async () => {
        calls += 1;
        if (calls <= refusals) {
          throw revoked();
        }
        return [];
      },
    };
    const query = new Request(fakeConnection).query('SELECT 1');
    if (refusals === 1) {
      t.deepEqual((await query).IRecordSets, []);
    } else {
      await t.throwsAsync(query, {
        message: new RegExp(`^${MARS_REQUEST_REVOKED}: `),
      });
    }
    t.is(calls, 2, `refusals ${refusals}`);
  }
});

/**
 * A connection whose MARS requests refuse their first command as revoked
 * while `refused` lasts, and fail later calls with `later`.
 */
function refusingConnection({ refused, later = null }) {
  const created = [];
  return {
    created,
    isMarsEnabled: () => true,
    getEncoding: () => 'utf-8',
    createRequest: async () => {
      const req = { started: false, closed: false };
      const start = async () => {
        if (created.length <= refused) {
          throw revoked();
        }
        req.started = true;
      };
      Object.assign(req, {
        execute: start,
        executeProc: start,
        fetchChunk: async () => {
          if (later) {
            throw later;
          }
          return null;
        },
        nextResultSet: async () => false,
        getReturnValues: async () => null,
        closeQuery: async () => {},
        close: async () => {
          req.closed = true;
        },
      });
      created.push(req);
      return req;
    },
  };
}

test('Request starts a parameterized query or procedure refused as revoked once more on a new request', async (t) => {
  const runs = {
    query: (connection) => {
      const request = new Request(connection);
      request.input('@v', TYPES.Int, 1);
      return request.query('SELECT @v');
    },
    procedure: (connection) => new Request(connection).execute('dbo.p'),
  };
  for (const [name, run] of Object.entries(runs)) {
    const once = refusingConnection({ refused: 1 });
    const result = await run(once);
    t.deepEqual(result.IRecordSets, [], name);
    t.deepEqual(
      once.created.map((req) => [req.started, req.closed]),
      [
        [false, true],
        [true, true],
      ],
      name,
    );

    const twice = refusingConnection({ refused: 2 });
    await t.throwsAsync(
      run(twice),
      { message: new RegExp(`^${MARS_REQUEST_REVOKED}: `) },
      name,
    );
    t.is(twice.created.length, 2, name);
    t.true(
      twice.created.every((req) => req.closed),
      name,
    );
  }
});

test('Request does not run again a MARS command that started or failed otherwise', async (t) => {
  const parameterized = (connection) => {
    const request = new Request(connection);
    request.input('@v', TYPES.Int, 1);
    return request.query('SELECT @v');
  };

  const started = refusingConnection({ refused: 0, later: revoked() });
  await t.throwsAsync(parameterized(started), {
    message: new RegExp(`^${MARS_REQUEST_REVOKED}: `),
  });
  t.is(started.created.length, 1);

  const failure = new Error(
    'Failed to execute query: Usage Error: invalid parameter',
  );
  let calls = 0;
  const failing = {
    isMarsEnabled: () => true,
    getEncoding: () => 'utf-8',
    queryRawOnNewRequest: async () => {
      calls += 1;
      throw failure;
    },
  };
  await t.throwsAsync(new Request(failing).query('SELECT 1'), { is: failure });
  t.is(calls, 1);
});
