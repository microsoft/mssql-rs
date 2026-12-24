#!/bin/bash
# Run Kerberos tests on a specific Linux distribution
# Usage: ./run-kerberos-tests.sh <profile> [--ci] [--archive]
#
# Profiles (matching CI matrix from validation-pipeline.yml):
#   Alpine: alpine318, alpine319, alpine320, alpine321
#   Debian: debian
#   Ubuntu: ubuntu22, ubuntu24
#   RHEL:   rhel9
#   Oracle: oracle9
#
# Options:
#   --ci       Run in CI mode (use cargo-nextest, output JUnit XML)
#   --archive  Use pre-built nextest archive (faster, requires archive file)
#
# Examples:
#   ./run-kerberos-tests.sh ubuntu22                    # Local testing (compile from source)
#   ./run-kerberos-tests.sh ubuntu22 --ci               # CI mode with JUnit output
#   ./run-kerberos-tests.sh ubuntu22 --ci --archive     # CI mode with pre-built archive (fastest)

set -e

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# Source credentials from .env file
if [ -f "$SCRIPT_DIR/.env" ]; then
    set -a
    source "$SCRIPT_DIR/.env"
    set +a
else
    echo "ERROR: .env file not found. Run ./generate-env.sh first"
    exit 1
fi

# Verify required environment variables
if [ -z "$KERBEROS_TEST_USER_PASSWORD" ]; then
    echo "ERROR: KERBEROS_TEST_USER_PASSWORD not set in .env"
    exit 1
fi
TEST_USER_PASSWORD="$KERBEROS_TEST_USER_PASSWORD"

PROFILE="${1:-ubuntu22}"
CI_MODE=false
ARCHIVE_MODE=false

# Check for flags
for arg in "$@"; do
    if [ "$arg" == "--ci" ]; then
        CI_MODE=true
    fi
    if [ "$arg" == "--archive" ]; then
        ARCHIVE_MODE=true
    fi
done

# Archive name (glibc for deb/rhel, musl for alpine)
case "$PROFILE" in
    alpine*) ARCHIVE_NAME="tdslib-nextest-musl.tar.zst" ;;
    *)       ARCHIVE_NAME="tdslib-nextest.tar.zst" ;;
esac

# RUSTFLAGS for musl targets: disable static linking to allow dlopen for GSSAPI
# Rust defaults to static linking on musl, but GSSAPI requires dynamic linking
# because the library is loaded at runtime via dlopen()
case "$PROFILE" in
    alpine*) MUSL_RUSTFLAGS='-C target-feature=-crt-static' ;;
    *)       MUSL_RUSTFLAGS='' ;;
esac

# Credential caches the tests use, defined once for every mode: testuser's
# default cache, pooluser's own cache, and a DIR: collection holding testuser's
# ticket in two caches (tkt1, tkt2).
DEFAULT_CCACHE="FILE:/tmp/krb5cc_0"
SECOND_CCACHE="FILE:/tmp/krb5cc_pool"
COLLECTION_DIR="/tmp/krb5tickets"
# In CI a test whose fixture is missing fails instead of skipping its body.
REQUIRE_FIXTURES=""
if [ "$CI_MODE" = true ] || [ -n "${CI:-}" ] || [ -n "${TF_BUILD:-}" ]; then
    REQUIRE_FIXTURES=1
fi
# Set KRB5CCNAME explicitly for Heimdal Kerberos (Alpine) compatibility.
KERBEROS_ENV=(
    -e KERBEROS_TEST=1
    -e KERBEROS_REQUIRE_FIXTURES="$REQUIRE_FIXTURES"
    -e KRB5CCNAME="$DEFAULT_CCACHE"
    -e KERBEROS_SECOND_CCACHE="$SECOND_CCACHE"
    -e KERBEROS_COLLECTION="DIR:$COLLECTION_DIR"
)

# Profiles that also run the pooled integrated tests through mssql-py-core:
# glibc distributions whose system Python meets its 3.11 minimum.
case "$PROFILE" in
    debian|ubuntu24) POOL_TESTS=true ;;
    *)               POOL_TESTS=false ;;
esac

# Map profile to container name
case "$PROFILE" in
    alpine318) CONTAINER_NAME="kerberos-client-alpine318" ;;
    alpine319) CONTAINER_NAME="kerberos-client-alpine319" ;;
    alpine320) CONTAINER_NAME="kerberos-client-alpine320" ;;
    alpine321) CONTAINER_NAME="kerberos-client-alpine321" ;;
    debian)    CONTAINER_NAME="kerberos-client-debian" ;;
    ubuntu22)  CONTAINER_NAME="kerberos-client-ubuntu22" ;;
    ubuntu24)  CONTAINER_NAME="kerberos-client-ubuntu24" ;;
    rhel9)     CONTAINER_NAME="kerberos-client-rhel9" ;;
    oracle9)   CONTAINER_NAME="kerberos-client-oracle9" ;;
    --ci)      
        echo "Error: Profile required before --ci flag"
        exit 1
        ;;
    *)
        echo "Error: Unknown profile '$PROFILE'"
        echo ""
        echo "Valid profiles (matching CI matrix):"
        echo "  Alpine: alpine318, alpine319, alpine320, alpine321"
        echo "  Debian: debian"
        echo "  Ubuntu: ubuntu22, ubuntu24"
        echo "  RHEL:   rhel9"
        echo "  Oracle: oracle9"
        exit 1
        ;;
esac

echo "=============================================="
echo "Kerberos Test Runner - $PROFILE"
echo "Container: $CONTAINER_NAME"
echo "CI Mode: $CI_MODE"
echo "Archive Mode: $ARCHIVE_MODE"
if [ "$ARCHIVE_MODE" = true ]; then
    echo "Archive: $ARCHIVE_NAME"
fi

# Verify container is running
if ! docker ps --format '{{.Names}}' | grep -q "^${CONTAINER_NAME}$"; then
    echo "Error: Container $CONTAINER_NAME is not running"
    echo ""
    echo "Start the environment with:"
    echo "  cd $SCRIPT_DIR"
    echo "  docker compose -f docker-compose-matrix.yml --profile $PROFILE up -d"
    exit 1
fi

echo ""
echo "Step 1: Configure Kerberos on client..."
echo "----------------------------------------------"

# Create krb5.conf in the container
docker exec "$CONTAINER_NAME" bash -c 'cat > /etc/krb5.conf << EOF
[libdefaults]
    default_realm = EXAMPLE.LOCAL
    dns_lookup_realm = false
    dns_lookup_kdc = false
    rdns = false

[realms]
    EXAMPLE.LOCAL = {
        kdc = dc.example.local
        admin_server = dc.example.local
    }

[domain_realm]
    .example.local = EXAMPLE.LOCAL
    example.local = EXAMPLE.LOCAL
EOF'

echo "✓ Kerberos configuration created"

echo ""
echo "Step 2: Acquire Kerberos ticket..."
echo "----------------------------------------------"

docker exec "$CONTAINER_NAME" bash -c "echo '$TEST_USER_PASSWORD' | kinit -c $DEFAULT_CCACHE testuser@EXAMPLE.LOCAL"
docker exec "$CONTAINER_NAME" klist -c "$DEFAULT_CCACHE"
# A second principal's ticket in its own cache, for the pooled-binding tests.
docker exec "$CONTAINER_NAME" bash -c "echo '$TEST_USER_PASSWORD' | kinit -c $SECOND_CCACHE pooluser@EXAMPLE.LOCAL"
# The first principal in two caches of one collection: two credential contexts.
docker exec "$CONTAINER_NAME" mkdir -p -m 700 "$COLLECTION_DIR"
for cache in tkt1 tkt2; do
    docker exec "$CONTAINER_NAME" bash -c "echo '$TEST_USER_PASSWORD' | kinit -c DIR::$COLLECTION_DIR/$cache testuser@EXAMPLE.LOCAL"
done

echo "✓ Kerberos ticket acquired"

bash "$SCRIPT_DIR/test-port-mismatch.sh" "$CONTAINER_NAME"

# Create workspace directory
docker exec "$CONTAINER_NAME" mkdir -p /workspace

# Both modes need the workspace at /workspace: source mode compiles it, and
# archive mode's --workspace-remap requires its Cargo.toml and reads the `ci`
# profile from .config/nextest.toml.
copy_workspace() {
    # Cargo.lock is gitignored, so CI checkouts have none.
    local paths=(Cargo.toml .config mssql-tds mssql-tds-cli mssql-mock-tds mssql-rs)
    if [ -f "$REPO_ROOT/Cargo.lock" ]; then
        paths+=(Cargo.lock)
    fi

    # Copy source code (excluding target, .git, and other build artifacts).
    # pipefail (scoped to this subshell) makes a failed tar fail the run instead
    # of being masked by the extracting docker exec.
    (
        set -o pipefail
        tar -C "$REPO_ROOT" \
            --exclude='target' \
            --exclude='.git' \
            --exclude='node_modules' \
            --exclude='__pycache__' \
            --exclude='*.pyc' \
            --exclude='mssql-js' \
            --exclude='mssql-mock-tds-py' \
            --exclude='mssql-py-core' \
            -cf - "${paths[@]}" \
            | docker exec -i "$CONTAINER_NAME" tar -xf - -C /workspace
    )

    # Create simplified workspace Cargo.toml (excludes mssql-js which isn't copied).
    # Must include [workspace.lints] since member crates use lints.workspace = true.
    docker exec -i "$CONTAINER_NAME" bash -c "cat > /workspace/Cargo.toml" << 'OUTER_EOF'
[workspace]
members = [
    "mssql-tds",
    "mssql-tds-cli",
    "mssql-mock-tds",
    "mssql-rs",
]
# Copied only for the pooled tests; outside the workspace, as in the repository.
exclude = ["mssql-py-core"]
resolver = "2"

[workspace.lints.rust]
unexpected_cfgs = { level = "warn", check-cfg = ['cfg(fuzzing)', 'cfg(feature, values("sspi", "gssapi", "integrated-auth"))'] }
OUTER_EOF
}

# Each test step records its exit status and still copies its JUnit report;
# the script fails after every report is copied, so failing tests publish.
archive_status=0
unit_status=0
e2e_status=0
pool_status=0

if [ "$ARCHIVE_MODE" = true ]; then
    # ============================================================
    # ARCHIVE MODE: Use pre-built nextest archive (fastest)
    # ============================================================
    echo ""
    echo "Step 3: Copy workspace and nextest archive to container..."
    echo "----------------------------------------------"
    
    # Archive should be in repo root (downloaded by CI)
    ARCHIVE_PATH="$REPO_ROOT/$ARCHIVE_NAME"
    if [ ! -f "$ARCHIVE_PATH" ]; then
        echo "ERROR: Archive not found: $ARCHIVE_PATH"
        echo "For CI: ensure archive is downloaded from build artifacts"
        echo "For local: run 'cargo nextest archive --archive-file $ARCHIVE_NAME' first"
        exit 1
    fi

    copy_workspace
    echo "✓ Workspace copied"
    
    docker cp "$ARCHIVE_PATH" "$CONTAINER_NAME:/workspace/$ARCHIVE_NAME"
    echo "✓ Archive copied: $ARCHIVE_NAME"
    
    echo ""
    echo "Step 4: Install cargo-nextest..."
    echo "----------------------------------------------"
    # Pre-built client images ship cargo-nextest in /usr/local/bin. Skip the
    # source build when that copy is the pinned version; reinstall (and say so)
    # when it is missing or a different version, so image drift is visible.
    docker exec "$CONTAINER_NAME" bash -c '
        NEXTEST_VERSION=0.9.99
        HAVE=$(cargo nextest --version 2>/dev/null)
        case "$HAVE" in
            *"$NEXTEST_VERSION"*)
                echo "cargo-nextest $NEXTEST_VERSION already present (pre-built image)"
                exit 0 ;;
        esac
        [ -n "$HAVE" ] && echo "Found [$HAVE], want $NEXTEST_VERSION; reinstalling"
        cargo install cargo-nextest --version "$NEXTEST_VERSION" --locked --force
    '
    echo "✓ cargo-nextest installed"
    
    echo ""
    echo "Step 5: Run Kerberos tests from archive..."
    echo "----------------------------------------------"
    
    # Run GSSAPI unit tests and Kerberos E2E tests from archive
    # Note: For musl, RUSTFLAGS is already baked into the archive - see archive build step
    docker exec "${KERBEROS_ENV[@]}" "$CONTAINER_NAME" bash -c "
        cd /workspace
        cargo nextest run \\
            --workspace-remap /workspace \\
            --archive-file $ARCHIVE_NAME \\
            -E 'test(test_gssapi) | test(kerberos)' \\
            --run-ignored all \\
            --profile ci \\
            --no-fail-fast
    " || archive_status=$?
    
    echo ""
    echo "Step 6: Copy JUnit XML results from container..."
    echo "----------------------------------------------"
    
    mkdir -p "$SCRIPT_DIR/test-results/$PROFILE"
    docker cp "$CONTAINER_NAME:/workspace/target/nextest/ci/junit.xml" "$SCRIPT_DIR/test-results/$PROFILE/junit.xml" 2>/dev/null || \
        echo "Warning: Could not copy junit.xml (tests may have failed)"
    
    if [ -f "$SCRIPT_DIR/test-results/$PROFILE/junit.xml" ]; then
        echo "✓ JUnit XML copied to: $SCRIPT_DIR/test-results/$PROFILE/junit.xml"
    fi
    
else
    # ============================================================
    # SOURCE MODE: Copy source and compile (slower, for local dev)
    # ============================================================
    echo ""
    echo "Step 3: Copy source code to container..."
    echo "----------------------------------------------"

    copy_workspace
    echo "✓ Source code copied"
    
    # In CI mode, install cargo-nextest
    if [ "$CI_MODE" = true ]; then
        echo ""
        echo "Step 4: Install cargo-nextest (CI mode)..."
        echo "----------------------------------------------"
        # Pre-built client images ship cargo-nextest in /usr/local/bin. Skip the
        # source build when that copy is the pinned version; reinstall (and say so)
        # when it is missing or a different version, so image drift is visible.
        docker exec "$CONTAINER_NAME" bash -c '
            NEXTEST_VERSION=0.9.99
            HAVE=$(cargo nextest --version 2>/dev/null)
            case "$HAVE" in
                *"$NEXTEST_VERSION"*)
                    echo "cargo-nextest $NEXTEST_VERSION already present (pre-built image)"
                    exit 0 ;;
            esac
            [ -n "$HAVE" ] && echo "Found [$HAVE], want $NEXTEST_VERSION; reinstalling"
            cargo install cargo-nextest --version "$NEXTEST_VERSION" --locked --force
        '
        echo "✓ cargo-nextest installed"
    fi
    
    echo ""
    echo "Step 5: Run GSSAPI unit tests..."
    echo "----------------------------------------------"
    
    # Set RUSTFLAGS for musl targets to enable dynamic linking for GSSAPI dlopen
    if [ "$CI_MODE" = true ]; then
        # CI mode: use nextest with JUnit output
        docker exec "${KERBEROS_ENV[@]}" -e RUSTFLAGS="$MUSL_RUSTFLAGS" "$CONTAINER_NAME" bash -c '
            cd /workspace
            cargo nextest run -p mssql-tds --features gssapi -E "test(test_gssapi)" --profile ci --no-fail-fast
        ' || unit_status=$?
        # The E2E run below rewrites junit.xml, so keep this step's report separately.
        mkdir -p "$SCRIPT_DIR/test-results/$PROFILE"
        docker cp "$CONTAINER_NAME:/workspace/target/nextest/ci/junit.xml" "$SCRIPT_DIR/test-results/$PROFILE/junit-gssapi.xml" 2>/dev/null || \
            echo "Warning: Could not copy the GSSAPI unit test junit.xml"
    else
        # Local mode: use cargo test
        docker exec "${KERBEROS_ENV[@]}" -e RUSTFLAGS="$MUSL_RUSTFLAGS" "$CONTAINER_NAME" bash -c '
            cd /workspace
            cargo test -p mssql-tds --features gssapi test_gssapi -- --nocapture
        '
    fi
    
    echo ""
    echo "Step 6: Run Kerberos E2E tests..."
    echo "----------------------------------------------"
    
    if [ "$CI_MODE" = true ]; then
        # CI mode: use nextest with JUnit output
        # Run ignored tests that require Kerberos environment
        docker exec "${KERBEROS_ENV[@]}" -e RUSTFLAGS="$MUSL_RUSTFLAGS" "$CONTAINER_NAME" bash -c '
            cd /workspace
            cargo nextest run -p mssql-tds --features gssapi -E "test(kerberos)" --run-ignored ignored-only --profile ci --no-fail-fast
        ' || e2e_status=$?
        
        echo ""
        echo "Step 7: Copy JUnit XML results from container..."
        echo "----------------------------------------------"
        
        mkdir -p "$SCRIPT_DIR/test-results/$PROFILE"
        docker cp "$CONTAINER_NAME:/workspace/target/nextest/ci/junit.xml" "$SCRIPT_DIR/test-results/$PROFILE/junit.xml" 2>/dev/null || \
            echo "Warning: Could not copy junit.xml (tests may have failed)"
        
        if [ -f "$SCRIPT_DIR/test-results/$PROFILE/junit.xml" ]; then
            echo "✓ JUnit XML copied to: $SCRIPT_DIR/test-results/$PROFILE/junit.xml"
        fi
    else
        # Local mode: use cargo test
        docker exec "${KERBEROS_ENV[@]}" -e RUSTFLAGS="$MUSL_RUSTFLAGS" "$CONTAINER_NAME" bash -c '
            cd /workspace
            cargo test -p mssql-tds --features gssapi kerberos -- --nocapture --ignored
        '
    fi
fi

# Pooled integrated authentication through mssql-py-core's private pool, live:
# identity resolution and keying, idle lookup and reuse, reset, and capacity
# after failed or cancelled checkouts. Built from source in both modes, since
# mssql-py-core is outside the workspace the nextest archive covers.
# Called as `run_pool_tests || pool_status=$?`, which disables errexit inside
# it, so every step that must stop the run returns its failure explicitly.
run_pool_tests() {
    if [ "$POOL_TESTS" != true ]; then
        echo "Pooled integrated tests run on the debian and ubuntu24 profiles; skipped on $PROFILE"
        return 0
    fi
    echo ""
    echo "Step 8: Run pooled integrated tests (mssql-py-core)..."
    echo "----------------------------------------------"
    (
        set -o pipefail
        tar -C "$REPO_ROOT" -cf - \
            mssql-py-core/Cargo.toml mssql-py-core/pytest.ini mssql-py-core/src \
            mssql-py-core/tests/__init__.py mssql-py-core/tests/test_async_pool_kerberos.py \
            | docker exec -i "$CONTAINER_NAME" tar -xf - -C /workspace
    ) || return $?
    docker exec "$CONTAINER_NAME" bash -c '
        set -e
        if ! python3 -c "import pytest" 2>/dev/null; then
            export DEBIAN_FRONTEND=noninteractive
            apt-get update -q && apt-get install -y -q python3 python3-pytest
        fi
        python3 -c "import sys; assert sys.version_info >= (3, 11), sys.version"
        cd /workspace/mssql-py-core
        cargo build --features pyo3/extension-module
        mkdir -p target/pytest-lib
        cp target/debug/libmssql_py_core.so target/pytest-lib/mssql_py_core.so
    ' || return $?
    # --noconftest: these tests need only their own fixtures, not the SQL ones.
    local status=0
    docker exec "${KERBEROS_ENV[@]}" "$CONTAINER_NAME" bash -c '
        cd /workspace/mssql-py-core
        PYTHONPATH=target/pytest-lib python3 -m pytest -p no:cacheprovider --noconftest \
            -rA --junitxml=target/pytest-kerberos-pool.xml tests/test_async_pool_kerberos.py
    ' || status=$?
    if [ "$CI_MODE" = true ]; then
        mkdir -p "$SCRIPT_DIR/test-results/$PROFILE" || return $?
        docker cp "$CONTAINER_NAME:/workspace/mssql-py-core/target/pytest-kerberos-pool.xml" \
            "$SCRIPT_DIR/test-results/$PROFILE/pytest-kerberos-pool.xml" || \
            echo "Warning: Could not copy pytest-kerberos-pool.xml"
    fi
    return "$status"
}
run_pool_tests || pool_status=$?

if [ "$archive_status" -ne 0 ] || [ "$unit_status" -ne 0 ] || [ "$e2e_status" -ne 0 ] || [ "$pool_status" -ne 0 ]; then
    echo ""
    echo "❌ Kerberos tests failed on $PROFILE (archive=$archive_status gssapi=$unit_status e2e=$e2e_status pool=$pool_status)"
    exit 1
fi

echo ""
echo "=============================================="
echo "✅ All Kerberos tests passed on $PROFILE!"
echo "=============================================="
