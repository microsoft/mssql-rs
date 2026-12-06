# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.

import importlib.util
import os
from pathlib import Path
import sys
import types
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]
CONFTEST = ROOT / "mssql-py-core" / "tests" / "conftest.py"


def fixture(function=None, **_):
    if function is None:
        return lambda decorated: decorated
    return function


pytest = types.ModuleType("pytest")
pytest.fixture = fixture
pytest.param = lambda *values, **_: values[0]
pytest.mark = types.SimpleNamespace(integration=object())
pytest.skip = unittest.skip
pytest.fail = AssertionError

dotenv = types.ModuleType("dotenv")
dotenv.load_dotenv = lambda *_: None

with mock.patch.dict(sys.modules, {"pytest": pytest, "dotenv": dotenv}):
    spec = importlib.util.spec_from_file_location("pycore_conftest", CONFTEST)
    pycore_conftest = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(pycore_conftest)


class RetryableIdentityError(Exception):
    pass


class NonRetryableIdentityError(Exception):
    pass


class CredentialUnavailableError(Exception):
    pass


class ServiceRequestError(Exception):
    pass


class ServiceResponseError(Exception):
    pass


class FakeCredential:
    def __init__(self, outcomes):
        self.outcomes = iter(outcomes)

    def get_token(self, scope):
        outcome = next(self.outcomes)
        if isinstance(outcome, Exception):
            raise outcome
        return types.SimpleNamespace(token=outcome)


class ManagedIdentityReadinessTests(unittest.TestCase):
    def setUp(self):
        pycore_conftest._MANAGED_IDENTITY_FAILURES.clear()
        pycore_conftest._managed_identity_credential.cache_clear()

    def test_retries_until_token_is_available(self):
        delays = []
        credential = FakeCredential(
            [RetryableIdentityError(), RetryableIdentityError(), "token"]
        )

        token = pycore_conftest._managed_identity_token(
            credential,
            attempts=3,
            retry_delay_seconds=2,
            retryable_exceptions=(RetryableIdentityError,),
            sleep=delays.append,
        )

        self.assertEqual(token, "token")
        self.assertEqual(delays, [2, 2])

    def test_last_retryable_error_is_preserved(self):
        credential = FakeCredential([RetryableIdentityError()] * 3)

        with self.assertRaises(RetryableIdentityError):
            pycore_conftest._managed_identity_token(
                credential,
                attempts=3,
                retry_delay_seconds=0,
                retryable_exceptions=(RetryableIdentityError,),
                sleep=lambda _: None,
            )

    def test_does_not_retry_unexpected_errors(self):
        credential = FakeCredential([NonRetryableIdentityError()])

        with self.assertRaises(NonRetryableIdentityError):
            pycore_conftest._managed_identity_token(
                credential,
                attempts=3,
                retryable_exceptions=(RetryableIdentityError,),
                sleep=lambda _: None,
            )

    def test_default_exception_policy_retries_sdk_transient_errors(self):
        identity = types.ModuleType("azure.identity")
        identity.CredentialUnavailableError = CredentialUnavailableError
        exceptions = types.ModuleType("azure.core.exceptions")
        exceptions.ServiceRequestError = ServiceRequestError
        exceptions.ServiceResponseError = ServiceResponseError
        azure = types.ModuleType("azure")
        azure.__path__ = []
        core = types.ModuleType("azure.core")
        core.__path__ = []

        with mock.patch.dict(
            sys.modules,
            {
                "azure": azure,
                "azure.core": core,
                "azure.core.exceptions": exceptions,
                "azure.identity": identity,
            },
        ):
            for error in (
                CredentialUnavailableError,
                ServiceRequestError,
                ServiceResponseError,
            ):
                with self.subTest(error=error.__name__):
                    delays = []
                    token = pycore_conftest._managed_identity_token(
                        FakeCredential([error(), "token"]),
                        attempts=2,
                        retry_delay_seconds=3,
                        sleep=delays.append,
                    )
                    self.assertEqual(token, "token")
                    self.assertEqual(delays, [3])

            with self.assertRaises(NonRetryableIdentityError):
                pycore_conftest._managed_identity_token(
                    FakeCredential([NonRetryableIdentityError()]),
                    attempts=2,
                    retry_delay_seconds=0,
                    sleep=lambda _: None,
                )

    def test_reuses_one_credential_instance_per_client_id(self):
        created = []
        identity = types.ModuleType("azure.identity")
        identity.ManagedIdentityCredential = lambda **kwargs: created.append(kwargs) or object()
        azure = types.ModuleType("azure")
        azure.__path__ = []

        pycore_conftest._managed_identity_credential.cache_clear()
        with mock.patch.dict(
            sys.modules,
            {"azure": azure, "azure.identity": identity},
        ):
            first = pycore_conftest._managed_identity_credential("client-id")
            second = pycore_conftest._managed_identity_credential("client-id")

        self.assertIs(first, second)
        self.assertEqual(created, [{"client_id": "client-id"}])

    def test_managed_identity_context_uses_cached_credential(self):
        with (
            mock.patch.object(
                pycore_conftest,
                "_managed_identity_token_for_client",
                return_value="token",
            ) as token,
            mock.patch.dict(
                os.environ,
                {"MI_CLIENT_ID": "client-id"},
                clear=True,
            ),
        ):
            context = pycore_conftest._build_context_managed_identity()

        token.assert_called_once_with("client-id")
        self.assertEqual(context["access_token"], "token")

    def test_terminal_failure_is_shared_across_consumers(self):
        credentials = {
            "client-a": FakeCredential([RetryableIdentityError()] * 3),
            "client-b": FakeCredential([RetryableIdentityError()] * 3),
        }
        with mock.patch.object(
            pycore_conftest,
            "_managed_identity_credential",
            side_effect=credentials.__getitem__,
        ):
            for client_id in ["client-a"] * 9:
                with self.assertRaises(RetryableIdentityError):
                    pycore_conftest._managed_identity_token_for_client(
                        client_id,
                        attempts=3,
                        retry_delay_seconds=0,
                        retryable_exceptions=(RetryableIdentityError,),
                        sleep=lambda _: None,
                    )

            with self.assertRaises(RetryableIdentityError):
                pycore_conftest._managed_identity_token_for_client(
                    "client-b",
                    attempts=3,
                    retry_delay_seconds=0,
                    retryable_exceptions=(RetryableIdentityError,),
                    sleep=lambda _: None,
                )

        self.assertEqual(list(credentials["client-a"].outcomes), [])
        self.assertEqual(list(credentials["client-b"].outcomes), [])

    def test_successful_token_is_refreshed_for_each_consumer(self):
        credential = FakeCredential(["first", "second"])
        with mock.patch.object(
            pycore_conftest,
            "_managed_identity_credential",
            return_value=credential,
        ):
            first = pycore_conftest._managed_identity_token_for_client(
                "client-id",
                retryable_exceptions=(RetryableIdentityError,),
            )
            second = pycore_conftest._managed_identity_token_for_client(
                "client-id",
                retryable_exceptions=(RetryableIdentityError,),
            )

        self.assertEqual((first, second), ("first", "second"))
        self.assertEqual(pycore_conftest._MANAGED_IDENTITY_FAILURES, {})

    def test_rejects_invalid_retry_configuration(self):
        with self.assertRaisesRegex(ValueError, "attempts"):
            pycore_conftest._managed_identity_token(
                FakeCredential([]),
                attempts=0,
            )
        with self.assertRaisesRegex(ValueError, "retry_delay_seconds"):
            pycore_conftest._managed_identity_token(
                FakeCredential([]),
                retry_delay_seconds=-1,
            )


if __name__ == "__main__":
    unittest.main()
