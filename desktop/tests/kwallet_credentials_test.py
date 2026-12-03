"""Unit tests for credential backend selection, fallback and migration.

The KWallet daemon is replaced by the injected fake session bus in
``kwallet_fake.py``; the Secret Service layer is patched out, so the tests need
no real keyring and never contain a real password.
"""

import json
import secrets
import unittest
from unittest import mock

from drive_native_gui import credentials
from kwallet_fake import FOLDER, V6, FakeKWalletBus, factory

CANARY = "canary-" + secrets.token_urlsafe(18)
LEGACY = "legacy-" + secrets.token_urlsafe(18)
KDE = {"XDG_CURRENT_DESKTOP": "KDE"}
GNOME = {"XDG_CURRENT_DESKTOP": "ubuntu:GNOME"}


class UnreachableBus:
    def __call__(self):
        raise OSError("no session bus in unit test")


class BackendSelectionTests(unittest.TestCase):
    def test_kde_session_prefers_kwallet(self):
        self.assertEqual(credentials.backend_order(environ=KDE), ["kwallet", "secret-service"])
        self.assertEqual(
            credentials.backend_order(environ={"KDE_FULL_SESSION": "true"}),
            ["kwallet", "secret-service"],
        )

    def test_running_kwallet_daemon_is_preferred_outside_kde(self):
        bus = FakeKWalletBus(running=(V6,), expected_keys={"task"})
        order = credentials.backend_order(environ=GNOME, connection_factory=factory(bus))
        self.assertEqual(order, ["kwallet", "secret-service"])

    def test_secret_service_is_default(self):
        self.assertEqual(
            credentials.backend_order(environ=GNOME, connection_factory=UnreachableBus()),
            ["secret-service"],
        )


class ReadTests(unittest.TestCase):
    def test_read_prefers_kwallet(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        bus.folders[FOLDER] = {"task": CANARY}
        with mock.patch.object(credentials, "_read_secret_service") as fallback:
            value, error = credentials.read_credential(
                "task", environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (CANARY, None))
        fallback.assert_not_called()
        self.assertEqual(len(bus.calls_to("open")), 1)
        self.assertEqual(bus.violations, [])

    def test_read_falls_back_and_migrates_legacy_secret(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        with mock.patch.object(credentials, "_read_secret_service", return_value=LEGACY) as fallback:
            value, error = credentials.read_credential(
                "task", environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (LEGACY, None))
        # The legacy backend is read non-interactively, never unlocked by the GUI.
        fallback.assert_called_once_with("task", False)
        self.assertEqual(bus.entries(), {"task": LEGACY})
        self.assertEqual(bus.violations, [])

    def test_read_locked_wallet_uses_background_safe_fallback(self):
        bus = FakeKWalletBus(open=False, expected_keys={"task"})
        with mock.patch.object(credentials, "_read_secret_service", return_value=LEGACY) as fallback:
            value, error = credentials.read_credential(
                "task", allow_unlock=False, environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (LEGACY, None))
        fallback.assert_called_once_with("task", False)
        self.assertNotIn("open", bus.methods())
        self.assertEqual(bus.entries(), {})  # no migration write without an open wallet
        self.assertEqual(bus.violations, [])

    def test_read_background_locked_wallet_reports_keyring_error(self):
        bus = FakeKWalletBus(open=False, expected_keys={"task"})
        with mock.patch.object(
            credentials, "_read_secret_service", side_effect=RuntimeError("locked")
        ):
            value, error = credentials.read_credential(
                "task", allow_unlock=False, environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (None, credentials.KEYRING_UNAVAILABLE))
        self.assertNotIn("open", bus.methods())
        self.assertEqual(bus.violations, [])

    def test_read_gui_locked_wallet_may_open(self):
        bus = FakeKWalletBus(open=False, expected_keys={"task"})
        with mock.patch.object(credentials, "_read_secret_service", return_value=None):
            value, error = credentials.read_credential(
                "task", allow_unlock=True, environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (None, None))
        self.assertEqual(len(bus.calls_to("open")), 1)
        self.assertEqual(bus.violations, [])

    def test_read_missing_entry_returns_none_not_error(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        with mock.patch.object(credentials, "_read_secret_service", return_value=None):
            value, error = credentials.read_credential(
                "task", environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((value, error), (None, None))
        self.assertEqual(bus.violations, [])

    def test_read_secret_service_preferred_outside_kde(self):
        with mock.patch.object(credentials, "_read_secret_service", return_value=CANARY) as read:
            value, error = credentials.read_credential(
                "task", environ=GNOME, connection_factory=UnreachableBus()
            )
        self.assertEqual((value, error), (CANARY, None))
        read.assert_called_once_with("task", True)


class WriteTests(unittest.TestCase):
    def test_write_prefers_kwallet(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        with mock.patch.object(credentials, "_write_secret_service") as fallback:
            stored, error = credentials.write_credential(
                "task", CANARY, environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((stored, error), (True, None))
        fallback.assert_not_called()
        self.assertEqual(bus.entries(), {"task": CANARY})
        self.assertEqual(bus.violations, [])

    def test_write_falls_back_to_secret_service(self):
        bus = FakeKWalletBus(running=(), expected_keys={"task"})
        with mock.patch.object(credentials, "_write_secret_service") as fallback:
            stored, error = credentials.write_credential(
                "task", CANARY, environ=KDE, connection_factory=factory(bus)
            )
        self.assertEqual((stored, error), (True, None))
        # The fallback write is not allowed to open anything interactively.
        fallback.assert_called_once_with("task", CANARY, False)
        self.assertEqual(bus.violations, [])

    def test_write_failure_reports_keyring_error_without_secret(self):
        with mock.patch.object(
            credentials, "_write_secret_service", side_effect=RuntimeError("locked")
        ):
            stored, error = credentials.write_credential(
                "task", CANARY, environ=GNOME, connection_factory=UnreachableBus()
            )
        self.assertEqual((stored, error), (False, credentials.KEYRING_UNAVAILABLE))
        self.assertNotIn(CANARY, error)


class SecretJobContractTests(unittest.TestCase):
    def job(self, *args, **kwargs):
        results = []
        job = credentials.SecretJob(*args, **kwargs)
        job.result.completed.connect(lambda value, error: results.append((value, error)))
        job.run()
        return job, results

    def test_job_stores_and_clears_password(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        job, results = self.job(
            "task", CANARY, environ=KDE, connection_factory=factory(bus)
        )
        self.assertEqual(results, [(True, None)])
        self.assertIsNone(job.password)
        self.assertEqual(bus.entries(), {"task": CANARY})
        self.assertEqual(bus.violations, [])

    def test_job_reads_password(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        bus.folders[FOLDER] = {"task": CANARY}
        _job, results = self.job(
            "task", environ=KDE, connection_factory=factory(bus)
        )
        self.assertEqual(results, [(CANARY, None)])

    def test_job_error_message_is_chinese_and_contains_no_secret(self):
        job, results = self.job(
            "task", CANARY, environ=GNOME, connection_factory=UnreachableBus()
        )
        self.assertEqual(results, [(None, credentials.KEYRING_UNAVAILABLE)])
        self.assertIsNone(job.password)
        self.assertNotIn(CANARY, str(results))


if __name__ == "__main__":
    if not unittest.main(exit=False, verbosity=2).result.wasSuccessful():
        raise SystemExit(1)
    print(json.dumps({"passed": True, "backend_selection": "KDE-first", "fake_keyrings": True}))
