// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import { openConnection, createContext } from '../__test__/db.mjs';
import Benchmark from 'benchmark';
import { Request } from '../dist/index.js';
import { decodeRawResult } from '../dist/decode.js';
import assert from 'node:assert/strict';

const [mode = 'off', flag] = process.argv.slice(2);
if (
  !['off', 'on', 'overlap'].includes(mode) ||
  (flag !== undefined && flag !== '--smoke') ||
  process.argv.length > 4
) {
  throw new Error('Usage: node query.mjs [off|on|overlap] [--smoke]');
}
const marsEnabled = mode !== 'off';
const workload =
  mode === 'overlap' ? 'SQL Server overlapping requests' : 'SQL Server Query';

async function querySqlServer(checkMode = false) {
  const context = { ...(await createContext()), marsEnabled };
  const connection = await openConnection(context);
  try {
    if (checkMode) assert.equal(connection.isMarsEnabled(), marsEnabled);
    if (mode !== 'overlap') {
      const result = await new Request(connection).query(
        'SELECT top(4) * FROM sys.columns',
      );
      assert.equal(result.rowCount, 4);
      return;
    }
    const a = await connection.createRequest();
    const b = await connection.createRequest();
    await a.execute('SELECT n FROM (VALUES (11),(12)) AS a(n) ORDER BY n');
    await b.execute('SELECT n FROM (VALUES (21),(22)) AS b(n) ORDER BY n');
    const [left, right] = await Promise.all([
      a.fetchChunk(1024),
      b.fetchChunk(1024),
    ]);
    assert.deepEqual(decodeRawResult(left.data).rows, [[11], [12]]);
    assert.deepEqual(decodeRawResult(right.data).rows, [[21], [22]]);
    assert.equal(left.hasMore || right.hasMore, false);
    await Promise.all([a.close(), b.close()]);
  } finally {
    await connection.close();
  }
}

await querySqlServer(true);
if (flag === '--smoke') {
  console.log(JSON.stringify({ workload, mode, smoke: true }));
} else {
  const measured = await new Promise((resolve, reject) => {
    const suite = new Benchmark.Suite();
    suite
      .add(workload, {
        defer: true,
        fn(deferred) {
          querySqlServer().then(
            () => deferred.resolve(),
            (error) => {
              reject(error);
              suite.abort();
              deferred.resolve();
            },
          );
        },
      })
      .on('error', (event) => reject(event.target.error))
      .on('complete', () => resolve(suite[0]))
      .run({ async: true });
  });
  assert.ok(measured.stats.sample.length && measured.hz > 0);
  console.log(
    JSON.stringify({
      workload,
      mode,
      hz: measured.hz,
      seconds: measured.stats.sample,
      relativeMarginOfErrorPercent: measured.stats.rme,
    }),
  );
}
