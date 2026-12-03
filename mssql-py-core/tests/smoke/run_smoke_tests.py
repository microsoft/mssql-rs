# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import os
import sys
import time


DEFAULT_RETRY_ATTEMPTS = 12
DEFAULT_RETRY_DELAY_SECONDS = 5
MANAGED_IDENTITY_SCOPE = "https://database.windows.net/.default"
MANAGED_IDENTITY_TOKEN_ENV = "MSSQL_SMOKE_MANAGED_IDENTITY_TOKEN"


def acquire_managed_identity_token(
    client_id,
    *,
    attempts=DEFAULT_RETRY_ATTEMPTS,
    retry_delay_seconds=DEFAULT_RETRY_DELAY_SECONDS,
    credential_factory=None,
    retryable_exceptions=None,
    sleep=time.sleep,
):
    if credential_factory is None:
        from azure.identity import ManagedIdentityCredential

        credential_factory = ManagedIdentityCredential
    if retryable_exceptions is None:
        from azure.core.exceptions import AzureError

        retryable_exceptions = (AzureError,)

    credential = credential_factory(client_id=client_id)
    for attempt in range(1, attempts + 1):
        try:
            return credential.get_token(MANAGED_IDENTITY_SCOPE).token
        except retryable_exceptions as error:
            if attempt == attempts:
                raise RuntimeError(
                    "Managed identity endpoint did not become ready "
                    f"after {attempts} attempts"
                ) from error
            print(
                "Managed identity endpoint is not ready "
                f"({type(error).__name__}); retry {attempt}/{attempts}",
                file=sys.stderr,
                flush=True,
            )
            sleep(retry_delay_seconds)

    raise AssertionError("unreachable")


def main(
    *,
    environ=None,
    token_acquirer=acquire_managed_identity_token,
    pytest_runner=None,
):
    environ = os.environ if environ is None else environ
    previous_token = environ.get(MANAGED_IDENTITY_TOKEN_ENV)

    try:
        if environ.get("SMOKE_AUTH_MODE") == "managed_identity":
            client_id = environ.get(
                "MI_CLIENT_ID", "d5c2ef7c-cb1b-4be6-b2bd-19ca351aed80"
            )
            environ[MANAGED_IDENTITY_TOKEN_ENV] = token_acquirer(client_id)

        if pytest_runner is None:
            import pytest

            pytest_runner = pytest.main

        return pytest_runner(
            [
                "tests/smoke/",
                "-v",
                "--tb=short",
                "--junitxml=/results/smoke-results.xml",
            ]
        )
    finally:
        if previous_token is None:
            environ.pop(MANAGED_IDENTITY_TOKEN_ENV, None)
        else:
            environ[MANAGED_IDENTITY_TOKEN_ENV] = previous_token


if __name__ == "__main__":
    raise SystemExit(main())
