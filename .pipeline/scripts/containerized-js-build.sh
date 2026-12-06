#!/bin/bash
set -e
export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends cmake
source ~/.cargo/env
export PATH="/root/.local/share/fnm:$PATH"
eval "$(fnm env --shell bash)"
fnm install 22.23.5
fnm use 22.23.5
corepack enable

# Enable corepack and allow automatic downloads without prompting (required for CI)
export COREPACK_ENABLE_DOWNLOAD_PROMPT=0
corepack enable

cd mssql-js
corepack yarn install --immutable
yarn build
ls lib/generated
# echo "Check for formatting"
# yarn format:check
echo "Compiling Typescript files"
yarn buildapi
