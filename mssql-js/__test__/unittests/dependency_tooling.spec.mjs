// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import test from 'ava';
import { randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { pipeline } from 'node:stream/promises';
import spawn from 'cross-spawn';
import * as tar from 'tar';

test('native package tracing can extract a compressed archive with strip', async (t) => {
  const root = path.resolve(`.dependency-test-${randomUUID()}`);
  const source = path.join(root, 'source');
  const destination = path.join(root, 'destination');
  const archive = path.join(root, 'package.tgz');
  try {
    await mkdir(path.join(source, 'package'), { recursive: true });
    await mkdir(destination);
    await writeFile(
      path.join(source, 'package', 'payload.txt'),
      'native payload',
    );
    await tar.create({ cwd: source, file: archive, gzip: true }, ['package']);
    await pipeline(
      createReadStream(archive),
      tar.extract({ cwd: destination, strip: 1 }),
    );
    t.is(
      await readFile(path.join(destination, 'payload.txt'), 'utf8'),
      'native payload',
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('tooling spawn preserves metacharacters as an argument', (t) => {
  const argument = 'literal & echo NOT_A_COMMAND | > ^ "quoted"';
  const result = spawn.sync(
    process.execPath,
    ['-e', 'process.stdout.write(process.argv[1])', argument],
    { encoding: 'utf8', shell: false },
  );
  t.is(result.status, 0, result.stderr || result.error?.message);
  t.is(result.stdout, argument);
});
