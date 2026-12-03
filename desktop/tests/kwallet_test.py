"""Unit tests for the KWallet backend using an injected fake session bus.

Run with ``PYTHONPATH=desktop python3 desktop/tests/kwallet_test.py``; needs
only ``jeepney`` (no Qt, no real wallet).  Canaries are synthetic values.
"""

import json
import secrets
import sys
import unittest

from drive_native_gui import kwallet
from kwallet_fake import FOLDER, V5, V6, FakeConnection, FakeKWalletBus, factory

CANARY = "canary-" + secrets.token_urlsafe(18)


class FakeConnectionFailure:
    def __call__(self):
        raise OSError("no session bus in unit test")


class DesktopDetectionTests(unittest.TestCase):
    def test_kde_desktop_variants(self):
        self.assertTrue(kwallet.kde_desktop({"XDG_CURRENT_DESKTOP": "KDE"}))
        self.assertTrue(kwallet.kde_desktop({"XDG_CURRENT_DESKTOP": "ubuntu:KDE"}))
        self.assertTrue(kwallet.kde_desktop({"KDE_FULL_SESSION": "true"}))
        self.assertTrue(kwallet.kde_desktop({"XDG_CURRENT_DESKTOP": "PLASMA"}))
        self.assertFalse(kwallet.kde_desktop({"XDG_CURRENT_DESKTOP": "ubuntu:GNOME"}))
        self.assertFalse(kwallet.kde_desktop({}))


class AvailabilityTests(unittest.TestCase):
    def test_running_daemon_is_available_without_activation(self):
        bus = FakeKWalletBus(running=(V6,))
        self.assertEqual(kwallet.service_wallet(factory(bus)), "kdewallet")
        self.assertTrue(kwallet.available(factory(bus)))
        # Detection must not start/wake a daemon or open a wallet.
        self.assertEqual(set(bus.methods()), {"NameHasOwner", "localWallet"})
        self.assertTrue(all(connection.closed for connection in bus.connections))

    def test_dormant_daemon_is_not_reported_available(self):
        bus = FakeKWalletBus(running=())
        self.assertIsNone(kwallet.service_wallet(factory(bus)))
        self.assertFalse(kwallet.available(factory(bus)))
        # NameHasOwner probes only: an activatable kwalletd must not be started.
        self.assertEqual(set(bus.methods()), {"NameHasOwner"})

    def test_unreachable_bus_is_unavailable(self):
        self.assertFalse(kwallet.available(FakeConnectionFailure()))

    def test_v5_service_is_accepted_when_v6_is_absent(self):
        bus = FakeKWalletBus(running=(V5,), open=True)
        self.assertTrue(kwallet.available(factory(bus)))
        self.assertEqual(kwallet.read_password("task", connection_factory=factory(bus)), None)
        self.assertIn("localWallet", bus.methods())

    def test_wallet_name_falls_back_to_kdewallet(self):
        bus = FakeKWalletBus(wallet="", open=True)
        self.assertEqual(kwallet.service_wallet(factory(bus)), "kdewallet")
        self.assertIsNone(kwallet.read_password("task", connection_factory=factory(bus)))


class SessionTests(unittest.TestCase):
    def test_write_read_delete_round_trip_on_one_connection(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        with kwallet.KWalletSession(allow_unlock=True, connection_factory=factory(bus)) as session:
            self.assertEqual(session.wallet, "kdewallet")
            self.assertIsNone(session.read("task"))
            self.assertTrue(session.write("task", CANARY))
            self.assertEqual(session.read("task"), CANARY)
            self.assertEqual(bus.entries(), {"task": CANARY})
            self.assertTrue(session.delete("task"))
            self.assertIsNone(session.read("task"))
        # Every credential operation ran on the connection that opened the
        # wallet; a handle from another connection would return -1.
        self.assertEqual(len(bus.connections), 1)
        self.assertTrue(bus.connections[0].closed)
        self.assertEqual([call[0] for call in bus.calls], [0] * len(bus.calls))
        self.assertEqual(bus.violations, [])

    def test_missing_entry_returns_none_without_error(self):
        bus = FakeKWalletBus(open=True)
        self.assertIsNone(kwallet.read_password("unknown", allow_unlock=True, connection_factory=factory(bus)))

    def test_missing_folder_returns_none(self):
        bus = FakeKWalletBus(open=True)
        bus.folders = {}
        self.assertIsNone(kwallet.read_password("unknown", allow_unlock=True, connection_factory=factory(bus)))

    def test_background_locked_wallet_does_not_open(self):
        bus = FakeKWalletBus(open=False)
        with self.assertRaises(kwallet.KWalletNotOpen):
            kwallet.read_password("task", allow_unlock=False, connection_factory=factory(bus))
        self.assertNotIn("open", bus.methods())
        self.assertFalse(bus.open)

    def test_gui_locked_wallet_may_open(self):
        bus = FakeKWalletBus(open=False, expected_keys={"task"})
        with kwallet.KWalletSession(allow_unlock=True, connection_factory=factory(bus)) as session:
            self.assertTrue(session.write("task", CANARY))
            self.assertEqual(session.read("task"), CANARY)
        self.assertTrue(bus.open)
        self.assertEqual(len(bus.calls_to("open")), 1)
        self.assertEqual(bus.violations, [])

    def test_cancelled_unlock_is_reported(self):
        bus = FakeKWalletBus(open=False, open_result=-2)
        with self.assertRaises(kwallet.KWalletNotOpen):
            kwallet.read_password("task", allow_unlock=True, connection_factory=factory(bus))
        self.assertFalse(bus.open)

    def test_write_failure_raises_without_secret_in_message(self):
        bus = FakeKWalletBus(open=True, write_code=-1, expected_keys={"task"})
        with self.assertRaises(kwallet.KWalletError) as raised:
            kwallet.write_password("task", CANARY, allow_unlock=True, connection_factory=factory(bus))
        self.assertNotIn(CANARY, str(raised.exception))
        self.assertEqual(bus.entries(), {})
        self.assertEqual(bus.violations, [])

    def test_remove_entry_and_folder(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        with kwallet.KWalletSession(allow_unlock=True, connection_factory=factory(bus)) as session:
            session.write("task", CANARY)
            self.assertFalse(session.delete("missing"))
            self.assertTrue(session.delete("task"))
            self.assertTrue(session.remove_folder())
            self.assertFalse(session.remove_folder())
        self.assertEqual(bus.violations, [])

    def test_fake_bus_rejects_wallet_as_folder_layout(self):
        # Regression guard for the real bug: folder-level KWallet methods take
        # (handle, folder, ..., appid); passing the wallet name as folder or the
        # password as appid must be recorded as a violation.
        from jeepney import DBusAddress, MessageType, new_method_call

        bus = FakeKWalletBus(open=True)
        connection = FakeConnection(bus)
        message = new_method_call(
            DBusAddress("/modules/kwalletd6", bus_name=V6, interface="org.kde.KWallet"),
            "hasFolder",
            "iss",
            (0, "kdewallet", FOLDER),
        )
        reply = connection.send_and_get_reply(message)
        self.assertEqual(reply.header.message_type, MessageType.error)
        self.assertEqual(len(bus.violations), 1)
        self.assertIn("wallet passed as folder", bus.violations[0])

    def test_unreachable_service_raises_unavailable(self):
        bus = FakeKWalletBus(running=())
        with self.assertRaises(kwallet.KWalletUnavailable):
            kwallet.read_password("task", allow_unlock=False, connection_factory=factory(bus))
        self.assertTrue(all(connection.closed for connection in bus.connections))

    def test_connection_factory_failure_is_wrapped(self):
        with self.assertRaises(kwallet.KWalletUnavailable):
            kwallet.read_password("task", allow_unlock=False, connection_factory=FakeConnectionFailure())

    def test_password_is_not_held_after_session_exit(self):
        bus = FakeKWalletBus(open=True, expected_keys={"task"})
        session = kwallet.KWalletSession(allow_unlock=True, connection_factory=factory(bus))
        with session:
            session.write("task", CANARY)
        self.assertIsNone(session._connection)
        self.assertIsNone(session._handle)
        self.assertEqual(bus.violations, [])


if __name__ == "__main__":
    if not unittest.main(exit=False, verbosity=2).result.wasSuccessful():
        raise SystemExit(1)
    print(json.dumps({"passed": True, "backend": "KWallet", "fake_session_bus": True}))
