"""Injected fake KWallet session bus shared by the keyring unit tests.

The fake speaks the exact ``org.kde.KWallet`` argument layout that real
kwalletd exposes (``handle, folder, key?, value?, appid`` — the wallet is
implied by the handle), validates the semantics of every folder-level call and
records a violation instead of silently accepting a malformed request.  That
keeps the classic "wallet passed as folder / password passed as appid" bug from
slipping through the unit tests.

Handles are bound to the connection that opened them, mirroring real kwalletd,
which forces ``open``+read/write onto one connection.  No test secret is a real
credential.
"""

from types import SimpleNamespace

from jeepney import HeaderFields, MessageType

V6 = "org.kde.kwalletd6"
V5 = "org.kde.kwalletd5"
FOLDER = "Drive Native"
APPLICATION = "drive-native"
WALLET = "kdewallet"

# Parameter names of the folder-level methods.  The daemon does not take a
# wallet argument here: access is scoped by the handle from open().
FOLDER_ARGS = {
    "hasFolder": ("handle", "folder", "appid"),
    "createFolder": ("handle", "folder", "appid"),
    "removeFolder": ("handle", "folder", "appid"),
}
ENTRY_ARGS = {
    "hasEntry": ("handle", "folder", "key", "appid"),
    "readPassword": ("handle", "folder", "key", "appid"),
    "removeEntry": ("handle", "folder", "key", "appid"),
}
WRITE_ARGS = ("handle", "folder", "key", "value", "appid")


class FakeReply:
    __slots__ = ("header", "body")

    def __init__(self, message_type, body=()):
        self.header = SimpleNamespace(message_type=message_type)
        self.body = body


class FakeConnection:
    """Connection double passed to ``KWalletSession(connection_factory=...)``."""

    def __init__(self, bus):
        self.bus = bus
        self.token = bus.connection_token
        bus.connection_token += 1
        self.closed = False
        bus.connections.append(self)

    def send_and_get_reply(self, message, *, timeout=None):
        fields = message.header.fields
        member = fields[HeaderFields.member]
        destination = fields.get(HeaderFields.destination)
        self.bus.calls.append((self.token, destination, member, message.body))
        return self.bus.handle(self, destination, member, message.body)

    def close(self):
        self.closed = True


class FakeKWalletBus:
    def __init__(
        self,
        *,
        running=(V6,),
        wallet=WALLET,
        open=False,
        open_result=None,
        write_code=0,
        expected_keys=None,
    ):
        self.running = set(running)
        self.wallet = wallet
        self.open = open
        self.open_result = open_result
        self.write_code = write_code
        #: When set, writePassword keys must belong to it (the stored task ids).
        self.expected_keys = expected_keys
        self.folders = {}
        self.handles = {}
        self._next_handle = 0
        self.calls = []
        self.violations = []
        self.connections = []
        self.connection_token = 0
        self.opened_handles = []

    # -- assertion helpers --------------------------------------------------
    def methods(self):
        return [call[2] for call in self.calls]

    def calls_to(self, member):
        return [call for call in self.calls if call[2] == member]

    def entries(self, folder=FOLDER):
        return dict(self.folders.get(folder, {}))

    # -- transport double ---------------------------------------------------
    def handle(self, connection, destination, member, body):
        if destination == "org.freedesktop.DBus":
            if member == "NameHasOwner":
                return FakeReply(MessageType.method_return, (body[0] in self.running,))
            return FakeReply(MessageType.error)
        if destination not in self.running:
            return FakeReply(MessageType.error)
        if member == "localWallet":
            return FakeReply(MessageType.method_return, (self.wallet,))
        if member == "isOpen":
            bad = self._validated(member, body, ("wallet",) if isinstance(body[0], str) else ("handle",))
            if bad:
                return bad
            if isinstance(body[0], int):
                return FakeReply(MessageType.method_return, (self._owned(connection, body[0]),))
            return FakeReply(MessageType.method_return, (self.open,))
        if member == "open":
            bad = self._validated(member, body, ("wallet", "window_id", "appid"))
            if bad:
                return bad
            return self._open(connection)
        if member == "close":
            if len(body) == 2:
                bad = self._validated(member, body, ("wallet", "force"))
            else:
                bad = self._validated(member, body, ("handle", "force", "appid"))
                if not bad:
                    self.handles.pop(body[0], None)
            return bad or FakeReply(MessageType.method_return, (0,))
        if member in FOLDER_ARGS:
            bad = self._validated(member, body, FOLDER_ARGS[member])
            if bad:
                return bad
            handle, folder, _appid = body
            if not self._owned(connection, handle):
                return FakeReply(MessageType.method_return, (False,))
            if member == "hasFolder":
                return FakeReply(MessageType.method_return, (folder in self.folders,))
            if member == "createFolder":
                self.folders.setdefault(folder, {})
                return FakeReply(MessageType.method_return, (True,))
            existed = self.folders.pop(folder, None) is not None
            return FakeReply(MessageType.method_return, (existed,))
        if member in ENTRY_ARGS:
            bad = self._validated(member, body, ENTRY_ARGS[member])
            if bad:
                return bad
            handle, folder, key, _appid = body
            if not self._owned(connection, handle):
                return FakeReply(MessageType.method_return, (False,))
            if member == "hasEntry":
                return FakeReply(MessageType.method_return, (key in self.folders.get(folder, {}),))
            if member == "readPassword":
                value = self.folders.get(folder, {}).get(key, "")
                return FakeReply(MessageType.method_return, (value,))
            self.folders.get(folder, {}).pop(key, None)
            return FakeReply(MessageType.method_return, (0,))
        if member == "writePassword":
            bad = self._validated(member, body, WRITE_ARGS)
            if bad:
                return bad
            if self.expected_keys is not None and body[2] not in self.expected_keys:
                return self._violation("writePassword: key is not a known task id")
            handle, folder, key, value, _appid = body
            if not self._owned(connection, handle) or folder not in self.folders:
                return FakeReply(MessageType.method_return, (-1,))
            if self.write_code == 0:
                self.folders[folder][key] = value
            return FakeReply(MessageType.method_return, (self.write_code,))
        return FakeReply(MessageType.error)

    def _validated(self, member, body, names):
        if len(body) != len(names):
            return self._violation(f"{member}: expected {len(names)} args, got {len(body)}")
        for index, name in enumerate(names):
            value = body[index]
            if name == "handle":
                if not isinstance(value, int) or isinstance(value, bool):
                    return self._violation(f"{member}: handle is not an int")
            elif name == "window_id":
                if not isinstance(value, int) or isinstance(value, bool):
                    return self._violation(f"{member}: window id is not an int64")
            elif name == "force":
                if not isinstance(value, bool):
                    return self._violation(f"{member}: force is not a bool")
            elif name == "wallet":
                expected = self.wallet or WALLET
                if value != expected:
                    return self._violation(f"{member}: wrong wallet {value!r}")
            elif name == "folder":
                if not isinstance(value, str) or not value:
                    return self._violation(f"{member}: folder is not a string")
                if value in (self.wallet, WALLET):
                    return self._violation(f"{member}: wallet passed as folder")
            elif name == "key":
                if not isinstance(value, str) or not value:
                    return self._violation(f"{member}: key is not a string")
            elif name == "value":
                if not isinstance(value, str):
                    return self._violation(f"{member}: value is not a string")
            elif name == "appid":
                if value != APPLICATION:
                    return self._violation(f"{member}: wrong appid {value!r}")
        return None

    def _violation(self, message):
        self.violations.append(message)
        return FakeReply(MessageType.error)

    def _open(self, connection):
        if not self.open:
            if self.open_result is not None and self.open_result < 0:
                return FakeReply(MessageType.method_return, (self.open_result,))
            self.open = True  # the fake user unlocked the wallet
        self._next_handle += 1
        handle = self._next_handle
        self.handles[handle] = connection.token
        self.opened_handles.append(handle)
        return FakeReply(MessageType.method_return, (handle,))

    def _owned(self, connection, handle):
        return self.handles.get(handle) == connection.token


def factory(bus):
    """Return a connection factory bound to ``bus``."""
    return lambda: FakeConnection(bus)
