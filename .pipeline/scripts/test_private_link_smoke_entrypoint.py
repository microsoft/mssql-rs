# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import contextlib
import importlib.util
import io
from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = ROOT / "mssql-py-core" / "tests" / "smoke" / "run_smoke_tests.py"
SPEC = importlib.util.spec_from_file_location("run_smoke_tests", MODULE_PATH)
RUN_SMOKE_TESTS = importlib.util.module_from_spec(SPEC)
assert SPEC.loader is not None
SPEC.loader.exec_module(RUN_SMOKE_TESTS)


class RetryableIdentityError(Exception):
    pass


class NonRetryableIdentityError(Exception):
    pass


class FakeCredential:
    def __init__(self, outcomes):
        self.outcomes = iter(outcomes)

    def get_token(self, scope):
        outcome = next(self.outcomes)
        if isinstance(outcome, Exception):
            raise outcome
        return type("AccessToken", (), {"token": outcome})()


class ManagedIdentityReadinessTests(unittest.TestCase):
    def test_retries_until_token_is_available(self):
        errors = []
        credential = FakeCredential(
            [RetryableIdentityError(), RetryableIdentityError(), "token"]
        )

        with contextlib.redirect_stderr(io.StringIO()):
            token = RUN_SMOKE_TESTS.acquire_managed_identity_token(
                "client-id",
                attempts=3,
                retry_delay_seconds=2,
                credential_factory=lambda **_: credential,
                retryable_exceptions=(RetryableIdentityError,),
                sleep=errors.append,
            )

        self.assertEqual(token, "token")
        self.assertEqual(errors, [2, 2])

    def test_fails_after_bounded_retries(self):
        credential = FakeCredential([RetryableIdentityError()] * 3)

        with self.assertRaisesRegex(RuntimeError, "after 3 attempts"):
            with contextlib.redirect_stderr(io.StringIO()):
                RUN_SMOKE_TESTS.acquire_managed_identity_token(
                    "client-id",
                    attempts=3,
                    retry_delay_seconds=0,
                    credential_factory=lambda **_: credential,
                    retryable_exceptions=(RetryableIdentityError,),
                    sleep=lambda _: None,
                )

    def test_does_not_retry_unexpected_errors(self):
        credential = FakeCredential([NonRetryableIdentityError()])

        with self.assertRaises(NonRetryableIdentityError):
            RUN_SMOKE_TESTS.acquire_managed_identity_token(
                "client-id",
                attempts=3,
                credential_factory=lambda **_: credential,
                retryable_exceptions=(RetryableIdentityError,),
                sleep=lambda _: None,
            )

    def test_managed_identity_mode_shares_prefetched_token_with_pytest(self):
        environ = {
            "SMOKE_AUTH_MODE": "managed_identity",
            "MI_CLIENT_ID": "client-id",
        }
        observed = {}

        def run_pytest(_):
            observed["token"] = environ[
                RUN_SMOKE_TESTS.MANAGED_IDENTITY_TOKEN_ENV
            ]
            return 0

        def acquire(client_id):
            observed["client_id"] = client_id
            return "token"

        result = RUN_SMOKE_TESTS.main(
            environ=environ,
            token_acquirer=acquire,
            pytest_runner=run_pytest,
        )

        self.assertEqual(result, 0)
        self.assertEqual(observed, {"client_id": "client-id", "token": "token"})
        self.assertNotIn(RUN_SMOKE_TESTS.MANAGED_IDENTITY_TOKEN_ENV, environ)

    def test_non_managed_identity_mode_skips_token_acquisition(self):
        environ = {"SMOKE_AUTH_MODE": "sql_auth"}

        result = RUN_SMOKE_TESTS.main(
            environ=environ,
            token_acquirer=lambda _: self.fail("unexpected token acquisition"),
            pytest_runner=lambda _: 0,
        )

        self.assertEqual(result, 0)


if __name__ == "__main__":
    unittest.main()
