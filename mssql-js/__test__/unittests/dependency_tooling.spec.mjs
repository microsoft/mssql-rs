// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

import test from 'ava';
import { randomUUID } from 'node:crypto';
import { createReadStream } from 'node:fs';
import {
  copyFile,
  mkdir,
  readFile,
  readdir,
  rm,
  writeFile,
} from 'node:fs/promises';
import { createRequire } from 'node:module';
import path from 'node:path';
import { spawnSync } from 'node:child_process';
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
    await tar.extract({
      input: createReadStream(archive),
      cwd: destination,
      strip: 1,
    });
    t.is(
      await readFile(path.join(destination, 'payload.txt'), 'utf8'),
      'native payload',
    );
    await t.throwsAsync(
      tar.extract({ input: Buffer.from('not an archive'), cwd: destination }),
    );
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test('native package commands settle installation and load the staged addon', async (t) => {
  const root = path.resolve(`.dependency-test-${randomUUID()}`);
  const binding = path.join(root, 'lib', 'binding');
  const generated = path.resolve('dist', 'generated');
  const candidates = (await readdir(generated)).filter(
    (name) =>
      name.startsWith(`mssql-js.${process.platform}-${process.arch}`) &&
      name.endsWith('.node'),
  );
  t.is(candidates.length, 1, 'Build the native addon before running this test');
  const require = createRequire(import.meta.url);
  const payload = 'native payload'.repeat(400_000);
  const environment = Object.fromEntries(
    [
      'PATH',
      'SystemRoot',
      'WINDIR',
      'TEMP',
      'TMP',
      'TMPDIR',
      'HOME',
      'LD_LIBRARY_PATH',
      'DYLD_LIBRARY_PATH',
    ]
      .filter((key) => process.env[key] !== undefined)
      .map((key) => [key, process.env[key]]),
  );
  const program = `
    const fs = require('node:fs');
    const assert = require('node:assert/strict');
    const gyp = {
      package_json: JSON.parse(fs.readFileSync('package.json', 'utf8')),
      opts: {
        module_root: process.cwd(),
        'build-from-source': false,
        'fallback-to-build': false,
        'update-binary': true,
      },
      todo: [],
    };
    let calls = 0;
    require(process.argv[1])(gyp, [], error => {
      assert.equal(++calls, 1);
      if (error) {
        console.error(error);
        process.exitCode = 1;
        return;
      }
      if (process.argv[2] === 'install') {
        assert.equal(fs.readFileSync('lib/binding/payload.txt', 'utf8'),
          'native payload'.repeat(400_000));
      }
      console.log('completed:' + process.argv[2]);
    });
  `;
  const run = (command) => {
    const result = spawnSync(
      process.execPath,
      [
        '-e',
        program,
        require.resolve(`@mapbox/node-pre-gyp/lib/${command}.js`),
        command,
      ],
      { cwd: root, env: environment, encoding: 'utf8', timeout: 30_000 },
    );
    t.is(result.status, 0, result.stderr || result.error?.message);
    t.true(result.stdout.includes(`completed:${command}`));
  };
  try {
    await mkdir(binding, { recursive: true });
    await copyFile(
      path.join(generated, candidates[0]),
      path.join(binding, 'fixture.node'),
    );
    await writeFile(path.join(binding, 'payload.txt'), payload);
    await writeFile(
      path.join(root, 'package.json'),
      JSON.stringify({
        name: 'mssql_tooling_fixture',
        version: '1.0.0',
        main: 'index.js',
        binary: {
          module_name: 'fixture',
          module_path: 'lib/binding',
          host: 'file://./mirror/',
          package_name: 'fixture.tgz',
        },
      }),
    );
    run('package');
    await mkdir(path.join(root, 'mirror'));
    await copyFile(
      path.join(root, 'build', 'stage', 'fixture.tgz'),
      path.join(root, 'mirror', 'fixture.tgz'),
    );
    await rm(binding, { recursive: true });
    run('install');
    run('testpackage');
    t.is(await readFile(path.join(binding, 'payload.txt'), 'utf8'), payload);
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
