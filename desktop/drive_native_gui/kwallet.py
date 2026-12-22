"""KDE KWallet credential backend.

Fedora KDE unlocks the login wallet (``kdewallet``) through ``pam_kwallet`` at
login, while the GNOME Secret Service may be installed but stay locked forever
because SDDM runs no ``pam_gnome_keyring``.  On KDE we therefore talk to
``kwalletd`` directly over the session bus instead of ``org.freedesktop.secrets``.

KWallet handles are bound to the D-Bus connection that opened them: ``open``
must be called once per connection and the returned handle reused for every
read/write/remove on that same connection.  A different process (or a second
busctl invocation) gets ``-1`` when it writes with a foreign handle.  A
:class:`KWalletSession` owns exactly one connection plus one wallet handle, and
all operations of one credential job use that session.

The module is pure Python (``jeepney`` is already a runtime dependency of
``secretstorage`` and ships inside the PyInstaller bundle).  Jeepney is imported
lazily so a missing bundle entry degrades to the Secret Service backend instead
of breaking GUI start-up.  Nothing here ever logs or embeds secret values.
"""

import os

#: Folder (KWallet terminology for a namespace) that holds Drive Native secrets.
WALLET_FOLDER = "Drive Native"
#: Application id passed to KWallet; it shows up in the wallet access log.
APPLICATION = "drive-native"
#: Wallet used when ``localWallet()`` cannot be queried.
FALLBACK_WALLET = "kdewallet"

#: (bus name, object path) candidates, newest daemon first.
IMPLEMENTATIONS = (
    ("org.kde.kwalletd6", "/modules/kwalletd6"),
    ("org.kde.kwalletd5", "/modules/kwalletd5"),
)

INTERFACE = "org.kde.KWallet"

#: Prompt timeouts.  ``open()`` may wait for the user to unlock the wallet.
_OPEN_TIMEOUT = 120
_PROBE_TIMEOUT = 5
_CALL_TIMEOUT = 10


class KWalletError(RuntimeError):
    """KWallet was reachable but the operation failed (no secret in message)."""


class KWalletUnavailable(KWalletError):
    """No KWallet service answered on the session bus."""


class KWalletNotOpen(KWalletError):
    """The wallet is locked and this caller may not ask the user to unlock it."""


def _open_bus():
    """Open a blocking session-bus connection (lazy jeepney import).

    ``DBUS_SESSION_BUS_ADDRESS`` is present in systemd user services on Fedora;
    fall back to the standard ``$XDG_RUNTIME_DIR/bus`` socket so the start-up
    unlock service also works when that variable is absent.
    """
    try:
        from jeepney.io.blocking import open_dbus_connection
    except Exception as error:  # pragma: no cover - missing bundle entry
        raise KWalletUnavailable("KWallet 依赖不可用") from error
    address = os.environ.get("DBUS_SESSION_BUS_ADDRESS", "")
    runtime = os.environ.get("XDG_RUNTIME_DIR", "")
    bus = address or (
        "unix:path=" + os.path.join(runtime, "bus") if runtime else "SESSION"
    )
    try:
        return open_dbus_connection(bus=bus)
    except Exception as error:
        raise KWalletUnavailable("KWallet 会话总线不可用") from error


def kde_desktop(environ=None):
    """True when the session is a KDE Plasma desktop (or KDE-compatible)."""
    env = os.environ if environ is None else environ
    if env.get("KDE_FULL_SESSION"):
        return True
    desktop = " ".join(
        value
        for value in (
            env.get("XDG_CURRENT_DESKTOP"),
            env.get("XDG_SESSION_DESKTOP"),
            env.get("DESKTOP_SESSION"),
        )
        if value
    ).upper()
    return "KDE" in desktop or "PLASMA" in desktop


def _call(connection, address, method, signature=None, body=(), timeout=_CALL_TIMEOUT):
    """Invoke one KWallet method and return the reply body tuple."""
    from jeepney import MessageType, new_method_call

    message = new_method_call(address, method, signature, body)
    reply = connection.send_and_get_reply(message, timeout=timeout)
    if reply.header.message_type != MessageType.method_return:
        # Error replies carry no user-visible diagnosis worth forwarding; never
        # include method arguments here because some of them are secrets.
        raise KWalletError("KWallet 调用失败")
    return reply.body


_DBUS_SERVICE = "org.freedesktop.DBus"
_DBUS_PATH = "/org/freedesktop/DBus"
_DBUS_INTERFACE = "org.freedesktop.DBus"


def _wallet_name(connection, address):
    body = _call(connection, address, "localWallet", timeout=_PROBE_TIMEOUT)
    name = body[0] if body else ""
    return name or FALLBACK_WALLET


def _service_running(connection, service):
    """``NameHasOwner`` probe that never activates an activatable kwalletd."""
    from jeepney import DBusAddress

    bus = DBusAddress(_DBUS_PATH, bus_name=_DBUS_SERVICE, interface=_DBUS_INTERFACE)
    body = _call(connection, bus, "NameHasOwner", "s", (service,), timeout=_PROBE_TIMEOUT)
    return bool(body[0]) if body else False


def service_wallet(connection_factory=None):
    """Return the local wallet name when a KWallet daemon is running, else None.

    Only ``NameHasOwner`` and ``localWallet()`` are called here: the wallet is
    not opened, so no unlock prompt can appear and a merely activatable (but
    unused) kwalletd is not started as a side effect of backend detection.
    """
    from jeepney import DBusAddress

    connection = None
    try:
        connection = (connection_factory or _open_bus)()
        for service, path in IMPLEMENTATIONS:
            if not _service_running(connection, service):
                continue
            address = DBusAddress(path, bus_name=service, interface=INTERFACE)
            return _wallet_name(connection, address)
        return None
    except Exception:
        return None
    finally:
        if connection is not None:
            try:
                connection.close()
            except Exception:
                pass


def available(connection_factory=None):
    """True when a KWallet daemon is running on the session bus."""
    return service_wallet(connection_factory) is not None


class KWalletSession:
    """One session-bus connection with one open KWallet handle.

    ``allow_unlock=False`` is the background contract (start-up unlock service):
    a locked wallet raises :class:`KWalletNotOpen` and is never opened, so no
    KDE unlock dialog can appear.  ``allow_unlock=True`` is the interactive GUI
    contract: ``open()`` is attempted and may ask the user to unlock the wallet.
    """

    def __init__(
        self,
        *,
        allow_unlock=False,
        connection_factory=None,
        implementations=None,
        folder=WALLET_FOLDER,
    ):
        self.allow_unlock = allow_unlock
        self.folder = folder
        self._factory = connection_factory or _open_bus
        self._implementations = IMPLEMENTATIONS if implementations is None else tuple(implementations)
        self._connection = None
        self._address = None
        self.wallet = None
        self._handle = None

    def __enter__(self):
        try:
            connection = self._factory()
        except KWalletError:
            raise
        except Exception as error:
            raise KWalletUnavailable("KWallet 会话总线不可用") from error
        self._connection = connection
        try:
            self._address = self._discover()
            self.wallet = _wallet_name(connection, self._address)
            self._handle = self._open_wallet()
        except BaseException:
            self._release()
            raise
        return self

    def __exit__(self, *_exc):
        self._release()
        return False

    # -- wallet lifecycle ---------------------------------------------------
    def _discover(self):
        from jeepney import DBusAddress

        last = None
        for service, path in self._implementations:
            address = DBusAddress(path, bus_name=service, interface=INTERFACE)
            try:
                # Let PAM start and unlock the login wallet. Calling localWallet
                # before it owns the name could auto-activate a locked daemon.
                if not self.allow_unlock and not _service_running(self._connection, service):
                    continue
                _call(self._connection, address, "localWallet", timeout=_PROBE_TIMEOUT)
            except Exception as error:
                last = error
                continue
            return address
        raise KWalletUnavailable("KWallet 服务不可用") from last

    def _is_open(self):
        body = _call(
            self._connection,
            self._address,
            "isOpen",
            "s",
            (self.wallet,),
            timeout=_PROBE_TIMEOUT,
        )
        return bool(body[0]) if body else False

    def _open_wallet(self):
        # Even an already-open wallet needs open() to obtain a connection-bound
        # handle; only the locked case may prompt.
        if not self._is_open() and not self.allow_unlock:
            raise KWalletNotOpen("KWallet 尚未解锁")
        body = _call(
            self._connection,
            self._address,
            "open",
            "sxs",
            (self.wallet, 0, APPLICATION),
            timeout=_OPEN_TIMEOUT if self.allow_unlock else _CALL_TIMEOUT,
        )
        handle = int(body[0]) if body else -1
        if handle < 0:
            raise KWalletNotOpen("KWallet 尚未解锁")
        return handle

    def _release(self):
        connection, address, handle = self._connection, self._address, self._handle
        self._connection = None
        self._address = None
        self._handle = None
        if connection is not None and address is not None and handle is not None:
            try:
                _call(
                    connection,
                    address,
                    "close",
                    "ibs",
                    (handle, False, APPLICATION),
                    timeout=_PROBE_TIMEOUT,
                )
            except Exception:
                pass
        if connection is not None:
            try:
                connection.close()
            except Exception:
                pass

    # -- secrets ------------------------------------------------------------
    def _has_folder(self):
        body = _call(
            self._connection,
            self._address,
            "hasFolder",
            "iss",
            (self._handle, self.folder, APPLICATION),
        )
        return bool(body[0]) if body else False

    def _has_entry(self, task_id):
        body = _call(
            self._connection,
            self._address,
            "hasEntry",
            "isss",
            (self._handle, self.folder, task_id, APPLICATION),
        )
        return bool(body[0]) if body else False

    def has_folder(self):
        """True when the credential folder exists in the wallet."""
        return self._has_folder()

    def has_entry(self, task_id):
        """True when a password is stored for ``task_id``."""
        return self._has_entry(task_id)

    def read(self, task_id):
        """Return the stored password for ``task_id``, or ``None`` when absent."""
        if not self._has_folder() or not self._has_entry(task_id):
            return None
        body = _call(
            self._connection,
            self._address,
            "readPassword",
            "isss",
            (self._handle, self.folder, task_id, APPLICATION),
        )
        value = body[0] if body else ""
        return value or None

    def write(self, task_id, password):
        """Create/replace the password for ``task_id``; True on success."""
        if not self._has_folder():
            created = _call(
                self._connection,
                self._address,
                "createFolder",
                "iss",
                (self._handle, self.folder, APPLICATION),
            )
            if not (created[0] if created else False) and not self._has_folder():
                raise KWalletError("KWallet 文件夹不可用")
        code = _call(
            self._connection,
            self._address,
            "writePassword",
            "issss",
            (self._handle, self.folder, task_id, password, APPLICATION),
        )
        if not code or int(code[0]) != 0:
            raise KWalletError("KWallet 写入失败")
        return True

    def delete(self, task_id):
        """Remove the stored password for ``task_id``; False when absent."""
        if not self._has_folder() or not self._has_entry(task_id):
            return False
        code = _call(
            self._connection,
            self._address,
            "removeEntry",
            "isss",
            (self._handle, self.folder, task_id, APPLICATION),
        )
        return bool(code) and int(code[0]) == 0

    def remove_folder(self):
        """Remove the credential folder itself; False when absent."""
        if not self._has_folder():
            return False
        body = _call(
            self._connection,
            self._address,
            "removeFolder",
            "iss",
            (self._handle, self.folder, APPLICATION),
        )
        return bool(body[0]) if body else False


def read_password(task_id, *, allow_unlock=False, connection_factory=None):
    with KWalletSession(allow_unlock=allow_unlock, connection_factory=connection_factory) as session:
        return session.read(task_id)


def write_password(task_id, password, *, allow_unlock=False, connection_factory=None):
    with KWalletSession(allow_unlock=allow_unlock, connection_factory=connection_factory) as session:
        return session.write(task_id, password)
