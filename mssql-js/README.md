# mssql-js

Experimental Node.js bindings for the
[mssql-tds](https://github.com/microsoft/mssql-rs/tree/main/mssql-tds) TDS protocol
client, using NAPI-RS and a TypeScript wrapper. The API and packaging
are under development; the instructions below use a local checkout, not a
supported npm release.

## Build from source

Install the repository's pinned Rust toolchain, Node.js, Corepack, and a native
compiler/linker (MSVC Build Tools on Windows). The package pins Yarn 4.12.0,
which fixes Git dependency cloning with Git 2.52 and later.
Development tooling uses Node.js 22.23.5; AVA 7 replaces the vulnerable
glob/minimatch dependency chain. CMake must be on `PATH`; Windows also needs
Git Bash and the Visual Studio CMake component for source dependency preparation.
On Windows, run the commands below in Git Bash, or put Git's `bin` directory
before Windows `System32` on `PATH` to avoid invoking the WSL Bash shim.
For Windows Git source checkouts, enable long paths for the current process:

```powershell
$env:GIT_CONFIG_COUNT = '1'
$env:GIT_CONFIG_KEY_0 = 'core.longpaths'
$env:GIT_CONFIG_VALUE_0 = 'true'
```

cross-spawn is forced to 7.1.2 from the registry, which fixes the Windows
command injection in [GHSA-w3gc-668g-rf8f](https://github.com/advisories/GHSA-w3gc-668g-rf8f).
The tar 8.1.3 source is pinned to its official release commit because the registry
does not serve the fixed package. The paired node-pre-gyp pin is the reviewed
tar-8 migration in [mapbox/node-pre-gyp#1032](https://github.com/mapbox/node-pre-gyp/pull/1032),
not a published release. Both source pins (tar and node-pre-gyp)
need maintainer acceptance until compatible registry packages are available.
Replace them when available; forcing tar 8 onto the unmodified caller is incompatible.
This development prerequisite does not change the package's consumer Node.js
engine or runtime dependencies. Linux also needs OpenSSL development
libraries and `pkg-config`.

On x86_64 macOS, set `MACOSX_DEPLOYMENT_TARGET=10.15` or later before
`yarn build` to meet the default TDS Network.framework requirement:

```sh
export MACOSX_DEPLOYMENT_TARGET=10.15
```

From `mssql-js`:

```sh
corepack enable
yarn install
yarn build
yarn buildapi
```

`yarn build` compiles the native addon; `yarn buildapi` compiles the TypeScript
wrapper into `dist`.

## Query a database

Set `SQL_PASSWORD` for a SQL Server login. Save this as `example.mjs` in
`mssql-js` after building, then run `node example.mjs`:

```js
import { create_connection, Request } from './dist/index.js';

const password = process.env.SQL_PASSWORD;
if (!password) throw new Error('Set SQL_PASSWORD');

const connection = await create_connection({
  serverName: 'localhost',
  port: 1433,
  userName: 'sa',
  password,
  database: 'master',
  trustServerCertificate: false,
});

try {
  const result = await new Request(connection).query('SELECT 1 AS value');
  console.log(result.IRecordSet);
} finally {
  await connection.close();
}
```

Connections require encryption. Use a server certificate trusted by the host;
set `trustServerCertificate: true` only for local testing with an untrusted
certificate.

## Development

- `yarn test` compiles TypeScript and runs the tests. Database tests use
  `SQL_PASSWORD`, `DB_HOST` (default `localhost`), and `DB_USER` (default `sa`),
  `DB_PORT` (default `1433`), and database `master`.
- `yarn lint` and `yarn format:check` check JS/TypeScript style.
- [Tracing configuration](https://github.com/microsoft/mssql-rs/blob/main/mssql-js/TRACING.md)
  documents diagnostic output and sensitive-data precautions.
- [Microbenchmark](https://github.com/microsoft/mssql-rs/blob/main/mssql-js/perf/README.md)
  measures a connection/query/close cycle.

## License

Licensed under the [MIT License](https://github.com/microsoft/mssql-rs/blob/main/LICENSE).
