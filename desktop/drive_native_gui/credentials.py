"""System keyring credential access; runs off the GUI thread, no plaintext fallback.

Two backends are supported:

* KWallet (KDE).  Fedora KDE unlocks ``kdewallet`` at login through
  ``pam_kwallet``, so the background start-up unlock service can read the saved
  NAS password without any user interaction.
* Secret Service (GNOME keyring and others).  Kept for GNOME sessions and as a
  one-time migration read for credentials written by older installations.

KDE sessions and running KWallet daemons prefer KWallet; every other session
prefers the Secret Service.  Only the preferred backend may unlock/prompt, and
only when the caller allows it: the background start-up unlock service passes
``allow_unlock=False`` and must never cause a dialog.
"""

from PySide6.QtCore import QObject, QRunnable, Signal, QThreadPool

from . import kwallet

KWALLET = "kwallet"
SECRET_SERVICE = "secret-service"

#: Single failure text surfaced by the GUI and the start-up unlock service.
KEYRING_UNAVAILABLE = "系统钥匙环不可用或尚未解锁，请手动输入密码。"


def backend_order(*, environ=None, connection_factory=None):
    """Return credential backends to consult, preferred first."""
    if kwallet.kde_desktop(environ) or kwallet.available(connection_factory):
        return [KWALLET, SECRET_SERVICE]
    return [SECRET_SERVICE]


def _read_secret_service(task_id, allow_unlock):
    import secretstorage

    connection = secretstorage.dbus_init()
    try:
        collection = secretstorage.Collection(connection)
        if collection.is_locked():
            if not allow_unlock:
                raise RuntimeError("background keyring locked")
            # unlock() returns True when the prompt was dismissed, i.e. failure.
            if collection.unlock(timeout=120):
                raise RuntimeError("unlock cancelled")
        attributes = {"application": "drive-native", "task": task_id}
        items = list(collection.search_items(attributes))
        if len(items) > 1:
            raise RuntimeError("ambiguous keyring identity")
        return items[0].get_secret().decode("utf-8") if items else None
    finally:
        connection.close()


def _write_secret_service(task_id, password, allow_unlock):
    import secretstorage

    connection = secretstorage.dbus_init()
    try:
        collection = secretstorage.get_default_collection(connection)
        if collection.is_locked():
            if not allow_unlock:
                raise RuntimeError("background keyring locked")
            if collection.unlock(timeout=120):
                raise RuntimeError("unlock cancelled")
        attributes = {"application": "drive-native", "task": task_id}
        collection.create_item(
            "Drive Native 登录凭据",
            attributes,
            password.encode("utf-8"),
            replace=True,
        )
    finally:
        connection.close()


def _read_backend(backend, task_id, allow_unlock, connection_factory):
    if backend == KWALLET:
        return kwallet.read_password(
            task_id, allow_unlock=allow_unlock, connection_factory=connection_factory
        )
    return _read_secret_service(task_id, allow_unlock)


def _write_backend(backend, task_id, password, allow_unlock, connection_factory):
    if backend == KWALLET:
        return kwallet.write_password(
            task_id, password, allow_unlock=allow_unlock, connection_factory=connection_factory
        )
    return _write_secret_service(task_id, password, allow_unlock)


def _migrate(task_id, password, preferred, connection_factory):
    """Copy a legacy Secret Service credential into KWallet, best effort.

    The write is never interactive: if the wallet closed again between the read
    and the write, skip the migration instead of showing an unlock prompt.
    """
    if preferred != KWALLET:
        return
    try:
        kwallet.write_password(
            task_id, password, allow_unlock=False, connection_factory=connection_factory
        )
    except Exception:
        pass


def read_credential(task_id, *, allow_unlock=True, environ=None, connection_factory=None):
    """Return ``(password, error)`` for the saved task credential.

    ``password`` is ``None`` when nothing is stored; ``error`` is set only when
    the keyring itself was unavailable (never when it is merely empty).
    """
    order = backend_order(environ=environ, connection_factory=connection_factory)
    preferred_usable = False
    failures = 0
    for index, backend in enumerate(order):
        interactive = allow_unlock and index == 0
        if index and backend == KWALLET and not kwallet.available(connection_factory):
            # Never start a dormant kwalletd while looking for legacy data.
            continue
        try:
            value = _read_backend(backend, task_id, interactive, connection_factory)
        except Exception:
            failures += 1
            continue
        if index == 0:
            preferred_usable = True
        if value is not None:
            # Login recovery is read-only. Leave migration to the GUI.
            if allow_unlock and index > 0 and preferred_usable:
                _migrate(task_id, value, order[0], connection_factory)
            return value, None
    if failures and not preferred_usable:
        return None, KEYRING_UNAVAILABLE
    return None, None


def write_credential(task_id, password, *, allow_unlock=True, environ=None, connection_factory=None):
    """Store the task credential, falling back to the other backend.

    Returns ``(stored, error)``.  The preferred backend may unlock/prompt when
    ``allow_unlock`` is true; the fallback is tried non-interactively.
    """
    order = backend_order(environ=environ, connection_factory=connection_factory)
    for index, backend in enumerate(order):
        interactive = allow_unlock and index == 0
        if index and backend == KWALLET and not kwallet.available(connection_factory):
            continue
        try:
            _write_backend(backend, task_id, password, interactive, connection_factory)
            return True, None
        except Exception:
            continue
    return False, KEYRING_UNAVAILABLE


class Result(QObject):
    completed = Signal(object, object)


class SecretJob(QRunnable):
    def __init__(
        self,
        task_id,
        password=None,
        *,
        allow_unlock=True,
        environ=None,
        connection_factory=None,
    ):
        super().__init__()
        self.task_id, self.password = task_id, password
        self.allow_unlock = allow_unlock
        self.environ = environ
        self.connection_factory = connection_factory
        self.result = Result()

    def run(self):
        value, error = None, None
        try:
            if self.password is not None:
                stored, error = write_credential(
                    self.task_id,
                    self.password,
                    allow_unlock=self.allow_unlock,
                    environ=self.environ,
                    connection_factory=self.connection_factory,
                )
                value = True if stored else None
            else:
                value, error = read_credential(
                    self.task_id,
                    allow_unlock=self.allow_unlock,
                    environ=self.environ,
                    connection_factory=self.connection_factory,
                )
        except Exception:
            value, error = None, KEYRING_UNAVAILABLE
        self.password = None
        self.result.completed.emit(value, error)


def secret_job(task_id, callback, password=None, *, allow_unlock=True):
    job = SecretJob(task_id, password, allow_unlock=allow_unlock)
    job.result.completed.connect(callback)
    QThreadPool.globalInstance().start(job)
    return job
