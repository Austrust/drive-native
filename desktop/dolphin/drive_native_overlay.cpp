/*
 * SPDX-FileCopyrightText: 2026 Drive Native contributors
 * SPDX-License-Identifier: MIT
 *
 * Drive Native overlay-icon plugin for Dolphin (KDE Plasma 6 / KF6).
 *
 * What it does
 * ------------
 * Dolphin (via KIO's KOverlayIconPlugin interface) asks this plugin for a list
 * of overlay icon names for every visible file.  We answer from an in-memory
 * cache with one of the emblems shipped by the main Drive Native package
 * (drive-native-local / -pinned / -online / -pending / -sync / -error).  The
 * mapping is identical to the Nemo/Nautilus provider in
 * desktop/filemanager/drive_native_provider.py (STATES).
 *
 * Contract with the file manager and safety rules
 * -----------------------------------------------
 *  * getOverlays() runs on the GUI thread and MUST NOT block.  It only does
 *    hash lookups: on a cache miss it enqueues the path, returns an empty list
 *    and later emits overlaysChanged(url, overlays) once the state is known.
 *    No synchronous D-Bus call, no file I/O, no directory listing, no writes.
 *  * Data source is the session bus only: org.drivenative.Client1 (default
 *    mount) and org.drivenative.Client1.i<32 hex> (multi-mount instances), both
 *    at /org/drivenative/Client1 with interface org.drivenative.Client1.
 *    GetOverview() -> JSON {"schema":1,"mount":...,"connection":...,"preview_only":...}
 *    GetStates(as) -> JSON {"schema":1,"entries":[{"path":...,"status":...,"error":...}]}
 *    Both calls are issued asynchronously with a 3 s timeout and with D-Bus
 *    service auto-start disabled (the file manager must never spawn a daemon).
 *  * Any error (no session bus, no service, malformed JSON, unknown schema,
 *    timeout) degrades to "no overlay" or, for an established mount whose
 *    per-path query failed, to the error emblem, which is then retried with a
 *    back-off.  The plugin never throws and never blocks the GUI.
 *  * Only local file:// URLs below a known mount root get an overlay.  Paths
 *    outside every root, non-local URLs and the mount root "/" are ignored.
 *  * Cache and bookkeeping structures are bounded (4096 entries) so a long
 *    Dolphin session cannot grow memory without limit.
 *  * StatusChanged / StatusChanged2 signals from any daemon invalidate the
 *    cache (debounced), and a 25 s maintenance timer retries failed queries
 *    and overview refreshes.  This keeps icons fresh even if a signal is
 *    missed (e.g. daemon restart).
 *
 * D-Bus callbacks run on the GUI thread through Qt's event loop; nothing here
 * touches another thread.
 */

#include <KOverlayIconPlugin>

#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusError>
#include <QDBusMessage>
#include <QDBusPendingCallWatcher>
#include <QDBusPendingReply>
#include <QDir>
#include <QElapsedTimer>
#include <QHash>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QJsonParseError>
#include <QJsonValue>
#include <QLoggingCategory>
#include <QPair>
#include <QRegularExpression>
#include <QSet>
#include <QStringList>
#include <QTimer>
#include <QUrl>
#include <QVector>

#include <algorithm>

// Logging is disabled by default; run
//   QT_LOGGING_RULES='drive_native.dolphin.debug=true'
// on Dolphin to see diagnostics.
Q_LOGGING_CATEGORY(lcDriveNativeDolphin, "drive_native.dolphin")

namespace
{

constexpr auto kObjectPath = "/org/drivenative/Client1";
constexpr auto kInterface = "org.drivenative.Client1";
constexpr int kSchemaVersion = 1;

constexpr int kMaxCacheEntries = 4096;
constexpr int kMaxSeenPaths = 4096;
constexpr int kMaxPendingPaths = 4096;
constexpr int kBatchSize = 256; // same upper bound as the Nemo provider
constexpr int kBatchDelayMs = 40;
constexpr int kQueryTimeoutMs = 3000;
constexpr int kOverviewTimeoutMs = 3000;
constexpr int kOverviewRetryMs = 5000;
constexpr int kOverviewMinIntervalMs = 1000;
constexpr int kSignalDebounceMs = 400;
constexpr int kMaintenanceMs = 25000;
constexpr int kRefreshBudgetPerTick = 256;
constexpr int kMaxConcurrentRequestsPerService = 2;
constexpr qint64 kFreshMs = 45000;      // soft refresh for resolved states
constexpr qint64 kErrorRetryMs = 12000; // retry failed/unknown states sooner
constexpr int kBusRetryMs = 15000;

constexpr auto kIconError = "drive-native-error";

/*!
 * Status -> emblem mapping.  Keep this in sync with STATES in
 * desktop/filemanager/drive_native_provider.py.  An empty result means the
 * status string is unknown to this version of the plugin.
 */
QString statusToIcon(const QString &status)
{
    static const QHash<QString, QString> mapping = {
        {QStringLiteral("local_complete"), QStringLiteral("drive-native-local")},
        {QStringLiteral("pinned_complete"), QStringLiteral("drive-native-pinned")},
        {QStringLiteral("online_only"), QStringLiteral("drive-native-online")},
        {QStringLiteral("mixed"), QStringLiteral("drive-native-online")},
        {QStringLiteral("downloading"), QStringLiteral("drive-native-sync")},
        {QStringLiteral("updating"), QStringLiteral("drive-native-sync")},
        {QStringLiteral("pinning"), QStringLiteral("drive-native-sync")},
        {QStringLiteral("initializing"), QStringLiteral("drive-native-pending")},
        {QStringLiteral("not_summarized"), QStringLiteral("drive-native-pending")},
        {QStringLiteral("download_retry"), QStringLiteral("drive-native-pending")},
        {QStringLiteral("update_retry"), QStringLiteral("drive-native-pending")},
        {QStringLiteral("pending_upload"), QStringLiteral("drive-native-pending")},
        {QStringLiteral("download_failed"), QStringLiteral("drive-native-error")},
        {QStringLiteral("update_failed"), QStringLiteral("drive-native-error")},
        {QStringLiteral("conflict"), QStringLiteral("drive-native-error")},
        {QStringLiteral("error"), QStringLiteral("drive-native-error")},
    };
    return mapping.value(status);
}

/*! True when \a path is a strict descendant of \a root, or equals \a root. */
bool isUnderRoot(const QString &path, const QString &root)
{
    if (root.isEmpty() || root == QLatin1String("/")) {
        return false;
    }
    if (path == root) {
        return true;
    }
    return path.size() > root.size() && path.startsWith(root)
        && path.at(root.size()) == QLatin1Char('/');
}

/*!
 * Normalise the mount field returned by GetOverview().
 * Returns an empty string for anything that is not a plausible mount point:
 * empty, relative, or "/" (a mount at the filesystem root would make every
 * file on the machine match, so it is treated as invalid on purpose).
 */
QString normalizeRoot(const QString &mount)
{
    if (mount.isEmpty() || !mount.startsWith(QLatin1Char('/'))) {
        return {};
    }
    const QString cleaned = QDir::cleanPath(mount);
    if (cleaned.isEmpty() || cleaned == QLatin1String("/")) {
        return {};
    }
    return cleaned;
}

} // namespace

class DriveNativeOverlayPlugin : public KOverlayIconPlugin
{
    Q_OBJECT
    Q_PLUGIN_METADATA(IID "org.kde.overlayicon.drivenative")

public:
    explicit DriveNativeOverlayPlugin(QObject *parent = nullptr);
    ~DriveNativeOverlayPlugin() override;

    QStringList getOverlays(const QUrl &item) override;

private Q_SLOTS:
    void onServiceNamesListed(QDBusPendingCallWatcher *watcher);
    void onNameOwnerChanged(const QString &name, const QString &oldOwner, const QString &newOwner);
    void onStatusChanged(qulonglong revision);
    void onStatusChanged2(qulonglong fromRevision,
                          qulonglong toRevision,
                          const QString &epoch,
                          bool reset,
                          bool overviewChanged,
                          const QString &changesJson);
    void pumpPending();
    void refreshAfterStatusSignal();
    void runMaintenance();

private:
    struct MountService {
        QString name;
        bool ownerPresent = false;
        QString root; // normalised absolute mount point, empty until known
        QString connection; // "online", "locked", ...
        bool previewOnly = false;
        bool overviewInFlight = false;
        qint64 overviewStartedMs = 0;
        int overviewFailures = 0;
        quint64 generation = 0; // bumped whenever the mount root changes
        int activeRequests = 0; // concurrent GetStates calls
    };

    struct CacheEntry {
        QString service;
        QStringList overlays;
        qint64 fetchedAtMs = 0;
        bool error = false;
        bool stale = false;
    };

    void ensureStarted();
    void startDiscovery();
    void listRunningServices();

    void addService(const QString &name);
    void dropService(const QString &name);
    bool matchesServiceName(const QString &name) const;

    void refreshOverview(const QString &name, bool force);
    void applyOverview(const QString &name, const QString &json, bool failed);
    void scheduleOverviewRetry(const QString &name);

    QString serviceForPath(const QString &path) const;
    void rememberPath(const QString &path);
    void enqueuePath(const QString &path, const QString &service);
    void enqueueUncachedPath(const QString &path, const QString &service);
    void sendStatesRequest(const QString &service, const QStringList &paths, quint64 generation);
    void applyStatesReply(const QString &service,
                          const QStringList &paths,
                          quint64 generation,
                          const QString &json,
                          bool failed);

    void refreshStaleEntries();
    void clearServiceCache(const QString &name, bool notify);
    void evictCacheIfNeeded();
    void pruneSeenPaths();
    qint64 nowMs() const;

    QHash<QString, MountService> m_services;
    QHash<QString, CacheEntry> m_cache;
    QHash<QString, qint64> m_seenPaths; // path -> last time Dolphin asked
    QHash<QString, QString> m_pending; // path -> service name
    QSet<QString> m_inFlight; // paths with a GetStates request in flight

    QTimer m_batchTimer;
    QTimer m_signalTimer;
    QTimer m_maintenanceTimer;
    QElapsedTimer m_clock;

    bool m_started = false;
    bool m_loggedBusMissing = false;
    qint64 m_nextDiscoveryAttemptMs = 0;
};

DriveNativeOverlayPlugin::DriveNativeOverlayPlugin(QObject *parent)
    : KOverlayIconPlugin(parent)
{
}

DriveNativeOverlayPlugin::~DriveNativeOverlayPlugin() = default;

/* ------------------------------------------------------------------------- */
/* KOverlayIconPlugin interface                                              */
/* ------------------------------------------------------------------------- */

QStringList DriveNativeOverlayPlugin::getOverlays(const QUrl &item)
{
    ensureStarted();

    if (!item.isLocalFile()) {
        return {};
    }
    const QString path = QDir::cleanPath(item.toLocalFile());
    if (path.isEmpty() || !path.startsWith(QLatin1Char('/'))) {
        return {};
    }

    // Remember what the file manager is looking at.  If the mount root is not
    // known yet (daemon still starting, cold start race), the paths are
    // replayed once GetOverview() tells us the root.
    rememberPath(path);

    const QString service = serviceForPath(path);
    if (service.isEmpty()) {
        return {};
    }

    const auto cached = m_cache.constFind(path);
    if (cached != m_cache.cend()) {
        if (cached->service != service) {
            // Another mount (typically a deeper nested one) now owns this path.
            enqueuePath(path, service);
            return cached->overlays;
        }
        const qint64 age = nowMs() - cached->fetchedAtMs;
        const bool expired = cached->error ? age > kErrorRetryMs : age > kFreshMs;
        if (expired || cached->stale) {
            enqueuePath(path, cached->service);
        }
        return cached->overlays;
    }

    enqueuePath(path, service);
    return {};
}

/* ------------------------------------------------------------------------- */
/* Lifecycle and service discovery                                          */
/* ------------------------------------------------------------------------- */

void DriveNativeOverlayPlugin::ensureStarted()
{
    if (m_started) {
        return;
    }
    // A plugin can only be instantiated by an application with an event loop;
    // stay inert (never crash) if that is somehow not the case.
    if (!QCoreApplication::instance()) {
        return;
    }

    m_started = true;
    m_clock.start();

    m_batchTimer.setSingleShot(true);
    connect(&m_batchTimer, &QTimer::timeout, this, &DriveNativeOverlayPlugin::pumpPending);

    m_signalTimer.setSingleShot(true);
    connect(&m_signalTimer, &QTimer::timeout, this, &DriveNativeOverlayPlugin::refreshAfterStatusSignal);

    m_maintenanceTimer.setInterval(kMaintenanceMs);
    connect(&m_maintenanceTimer, &QTimer::timeout, this, &DriveNativeOverlayPlugin::runMaintenance);
    m_maintenanceTimer.start();

    // Do not touch the bus from inside getOverlays(); let the host event loop
    // settle first.
    QTimer::singleShot(0, this, [this] { startDiscovery(); });
}

void DriveNativeOverlayPlugin::startDiscovery()
{
    if (!m_started) {
        return;
    }

    QDBusConnection bus = QDBusConnection::sessionBus();
    if (!bus.isConnected()) {
        if (!m_loggedBusMissing) {
            m_loggedBusMissing = true;
            qCInfo(lcDriveNativeDolphin) << "no D-Bus session bus; Drive Native overlays disabled";
        }
        QTimer::singleShot(kBusRetryMs, this, [this] { startDiscovery(); });
        return;
    }

    // NameOwnerChanged is a plain (sss) signal, so a normal slot connection is
    // reliable.  An empty service argument means "from any sender".
    if (!bus.connect(QString(),
                     QStringLiteral("/org/freedesktop/DBus"),
                     QStringLiteral("org.freedesktop.DBus"),
                     QStringLiteral("NameOwnerChanged"),
                     QStringLiteral("sss"),
                     this,
                     SLOT(onNameOwnerChanged(QString,QString,QString)))) {
        qCWarning(lcDriveNativeDolphin) << "could not subscribe to NameOwnerChanged";
    }

    // StatusChanged(t) and StatusChanged2(ttsbbs) are emitted by every daemon
    // instance.  A missed signal only costs freshness: the maintenance timer
    // still refreshes expired entries.
    if (!bus.connect(QString(),
                     QString::fromLatin1(kObjectPath),
                     QString::fromLatin1(kInterface),
                     QStringLiteral("StatusChanged"),
                     QStringLiteral("t"),
                     this,
                     SLOT(onStatusChanged(qulonglong)))) {
        qCDebug(lcDriveNativeDolphin) << "StatusChanged signal is not connectable";
    }
    if (!bus.connect(QString(),
                     QString::fromLatin1(kObjectPath),
                     QString::fromLatin1(kInterface),
                     QStringLiteral("StatusChanged2"),
                     QStringLiteral("ttsbbs"),
                     this,
                     SLOT(onStatusChanged2(qulonglong,qulonglong,QString,bool,bool,QString)))) {
        qCDebug(lcDriveNativeDolphin) << "StatusChanged2 signal is not connectable";
    }

    listRunningServices();
}

void DriveNativeOverlayPlugin::listRunningServices()
{
    m_nextDiscoveryAttemptMs = nowMs() + kBusRetryMs;

    QDBusMessage message =
        QDBusMessage::createMethodCall(QStringLiteral("org.freedesktop.DBus"),
                                       QStringLiteral("/org/freedesktop/DBus"),
                                       QStringLiteral("org.freedesktop.DBus"),
                                       QStringLiteral("ListNames"));
    message.setAutoStartService(false);

    auto *watcher = new QDBusPendingCallWatcher(
        QDBusConnection::sessionBus().asyncCall(message, kQueryTimeoutMs), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this,
            &DriveNativeOverlayPlugin::onServiceNamesListed);
}

void DriveNativeOverlayPlugin::onServiceNamesListed(QDBusPendingCallWatcher *watcher)
{
    QDBusPendingReply<QStringList> reply = *watcher;
    watcher->deleteLater();

    if (reply.isError()) {
        qCDebug(lcDriveNativeDolphin) << "ListNames failed:" << reply.error().message();
        return;
    }

    const QStringList names = reply.value();
    for (const QString &name : names) {
        if (matchesServiceName(name)) {
            addService(name);
        }
    }
}

bool DriveNativeOverlayPlugin::matchesServiceName(const QString &name) const
{
    static const QRegularExpression pattern(
        QStringLiteral("^org\\.drivenative\\.Client1(?:\\.i[0-9a-f]{32})?$"));
    return pattern.match(name).hasMatch();
}

void DriveNativeOverlayPlugin::onNameOwnerChanged(const QString &name,
                                                  const QString &oldOwner,
                                                  const QString &newOwner)
{
    if (!matchesServiceName(name)) {
        return;
    }
    if (!newOwner.isEmpty()) {
        addService(name);
    } else if (!oldOwner.isEmpty()) {
        dropService(name);
    }
}

void DriveNativeOverlayPlugin::addService(const QString &name)
{
    auto it = m_services.find(name);
    if (it == m_services.end()) {
        MountService service;
        service.name = name;
        it = m_services.insert(name, service);
    }

    MountService &service = *it;
    if (service.ownerPresent) {
        if (service.root.isEmpty()) {
            refreshOverview(name, true);
        }
        return;
    }

    service.ownerPresent = true;
    service.overviewFailures = 0;
    ++service.generation;
    qCInfo(lcDriveNativeDolphin) << "Drive Native D-Bus service appeared:" << name;
    refreshOverview(name, true);
}

void DriveNativeOverlayPlugin::dropService(const QString &name)
{
    auto it = m_services.find(name);
    if (it == m_services.end() || !it->ownerPresent) {
        return;
    }

    MountService &service = *it;
    service.ownerPresent = false;
    service.root.clear();
    service.overviewInFlight = false;
    service.overviewFailures = 0;
    service.activeRequests = 0;
    ++service.generation;
    clearServiceCache(name, true);
    qCInfo(lcDriveNativeDolphin) << "Drive Native D-Bus service disappeared:" << name;
}

/* ------------------------------------------------------------------------- */
/* Mount overview                                                            */
/* ------------------------------------------------------------------------- */

void DriveNativeOverlayPlugin::refreshOverview(const QString &name, bool force)
{
    auto it = m_services.find(name);
    if (it == m_services.end() || !it->ownerPresent) {
        return;
    }

    MountService &service = *it;
    if (service.overviewInFlight) {
        return;
    }
    const qint64 now = nowMs();
    if (!force && !service.root.isEmpty() && now - service.overviewStartedMs < kOverviewMinIntervalMs) {
        return;
    }

    service.overviewInFlight = true;
    service.overviewStartedMs = now;

    QDBusMessage message = QDBusMessage::createMethodCall(
        name, QString::fromLatin1(kObjectPath), QString::fromLatin1(kInterface),
        QStringLiteral("GetOverview"));
    // Never activate the daemon from the file manager.
    message.setAutoStartService(false);

    auto *watcher = new QDBusPendingCallWatcher(
        QDBusConnection::sessionBus().asyncCall(message, kOverviewTimeoutMs), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this,
            [this, name](QDBusPendingCallWatcher *call) {
                QDBusPendingReply<QString> reply = *call;
                call->deleteLater();
                if (reply.isError()) {
                    applyOverview(name, QString(), true);
                    return;
                }
                applyOverview(name, reply.value(), false);
            });
}

void DriveNativeOverlayPlugin::applyOverview(const QString &name, const QString &json, bool failed)
{
    auto it = m_services.find(name);
    if (it == m_services.end()) {
        return;
    }

    MountService &service = *it;
    service.overviewInFlight = false;
    if (!service.ownerPresent) {
        return;
    }

    QString root;
    QString connection;
    bool previewOnly = false;
    bool ok = false;

    if (!failed && !json.isEmpty()) {
        QJsonParseError parseError{};
        const QJsonDocument document = QJsonDocument::fromJson(json.toUtf8(), &parseError);
        if (parseError.error == QJsonParseError::NoError && document.isObject()) {
            const QJsonObject object = document.object();
            if (object.value(QStringLiteral("schema")).toInt(-1) == kSchemaVersion) {
                root = normalizeRoot(object.value(QStringLiteral("mount")).toString());
                if (!root.isEmpty()) {
                    connection = object.value(QStringLiteral("connection")).toString();
                    previewOnly = object.value(QStringLiteral("preview_only")).toBool(false);
                    ok = true;
                }
            }
        }
    }

    if (!ok) {
        ++service.overviewFailures;
        qCDebug(lcDriveNativeDolphin) << "GetOverview failed for" << name
                                      << "attempt" << service.overviewFailures;
        // A single failure keeps the last known root (transient stall); two in
        // a row means the mount is gone and stale badges must be withdrawn.
        if (service.overviewFailures >= 2 && !service.root.isEmpty()) {
            service.root.clear();
            ++service.generation;
            clearServiceCache(name, true);
        }
        scheduleOverviewRetry(name);
        return;
    }

    const bool rootChanged = service.root != root;
    service.overviewFailures = 0;
    if (rootChanged) {
        service.root = root;
        ++service.generation;
        clearServiceCache(name, true);
    }
    service.connection = connection;
    service.previewOnly = previewOnly;

    qCInfo(lcDriveNativeDolphin) << "mount overview" << name << "root" << root
                                 << "connection" << connection << "preview_only" << previewOnly;

    if (rootChanged) {
        // Replay everything Dolphin asked about before the root was known.
        for (auto seen = m_seenPaths.cbegin(); seen != m_seenPaths.cend(); ++seen) {
            if (isUnderRoot(seen.key(), root)) {
                enqueueUncachedPath(seen.key(), name);
            }
        }
        if (!m_pending.isEmpty() && !m_batchTimer.isActive()) {
            m_batchTimer.start(kBatchDelayMs);
        }
    }
}

void DriveNativeOverlayPlugin::scheduleOverviewRetry(const QString &name)
{
    auto it = m_services.find(name);
    if (it == m_services.end()) {
        return;
    }
    const int failures = it->overviewFailures;
    int delay = kOverviewRetryMs;
    if (failures > 1) {
        delay = std::min(30000, kOverviewRetryMs * (1 << std::min(failures - 1, 3)));
    }

    QTimer::singleShot(delay, this, [this, name] {
        auto service = m_services.find(name);
        if (service == m_services.end() || !service->ownerPresent
            || service->overviewInFlight || service->overviewFailures <= 0) {
            return;
        }
        refreshOverview(name, true);
    });
}

/* ------------------------------------------------------------------------- */
/* Per-path state queries                                                    */
/* ------------------------------------------------------------------------- */

QString DriveNativeOverlayPlugin::serviceForPath(const QString &path) const
{
    QString best;
    qsizetype bestLength = -1;
    for (auto it = m_services.cbegin(); it != m_services.cend(); ++it) {
        const MountService &service = it.value();
        if (!service.ownerPresent || !isUnderRoot(path, service.root)) {
            continue;
        }
        // Nested mounts: the deepest root owns the path.
        if (service.root.size() > bestLength) {
            bestLength = service.root.size();
            best = service.name;
        }
    }
    return best;
}

void DriveNativeOverlayPlugin::rememberPath(const QString &path)
{
    if (!m_seenPaths.contains(path)) {
        m_seenPaths.insert(path, nowMs());
        if (m_seenPaths.size() > kMaxSeenPaths) {
            pruneSeenPaths();
        }
        return;
    }
    m_seenPaths.insert(path, nowMs());
}

void DriveNativeOverlayPlugin::pruneSeenPaths()
{
    QVector<QPair<qint64, QString>> order;
    order.reserve(m_seenPaths.size());
    for (auto it = m_seenPaths.cbegin(); it != m_seenPaths.cend(); ++it) {
        order.append({it.value(), it.key()});
    }
    std::sort(order.begin(), order.end());
    const qsizetype removeCount = order.size() - kMaxSeenPaths + kMaxSeenPaths / 16;
    for (qsizetype i = 0; i < removeCount && i < order.size(); ++i) {
        m_seenPaths.remove(order.at(i).second);
    }
}

void DriveNativeOverlayPlugin::enqueuePath(const QString &path, const QString &service)
{
    const auto pending = m_pending.find(path);
    if (pending != m_pending.end()) {
        if (pending.value() != service) {
            pending.value() = service; // retarget a queued query
        }
        return;
    }
    if (m_inFlight.contains(path)) {
        return;
    }
    if (m_pending.size() >= kMaxPendingPaths) {
        return;
    }
    m_pending.insert(path, service);
    if (!m_batchTimer.isActive()) {
        m_batchTimer.start(kBatchDelayMs);
    }
}

void DriveNativeOverlayPlugin::enqueueUncachedPath(const QString &path, const QString &service)
{
    const auto cached = m_cache.constFind(path);
    if (cached != m_cache.cend()) {
        const qint64 age = nowMs() - cached->fetchedAtMs;
        const bool expired = cached->error ? age > kErrorRetryMs : age > kFreshMs;
        if (cached->service == service && !expired && !cached->stale) {
            return;
        }
    }
    enqueuePath(path, service);
}

void DriveNativeOverlayPlugin::pumpPending()
{
    if (m_pending.isEmpty()) {
        return;
    }

    QHash<QString, QStringList> groups;
    for (auto it = m_pending.begin(); it != m_pending.end();) {
        const auto service = m_services.constFind(it.value());
        if (service == m_services.cend() || !service->ownerPresent
            || !isUnderRoot(it.key(), service->root)
            || service->activeRequests >= kMaxConcurrentRequestsPerService) {
            // Drop paths whose mount is gone; leave paths for busy services in
            // the queue for a later tick.
            if (service == m_services.cend() || !service->ownerPresent
                || !isUnderRoot(it.key(), service->root)) {
                it = m_pending.erase(it);
            } else {
                ++it;
            }
            continue;
        }

        QStringList &group = groups[it.value()];
        if (group.size() >= kBatchSize) {
            ++it;
            continue;
        }
        group.append(it.key());
        it = m_pending.erase(it);
    }

    for (auto group = groups.begin(); group != groups.end(); ++group) {
        auto service = m_services.find(group.key());
        if (service == m_services.end() || group.value().isEmpty()) {
            continue;
        }
        ++service->activeRequests;
        sendStatesRequest(group.key(), group.value(), service->generation);
    }

    if (!m_pending.isEmpty() && !m_batchTimer.isActive()) {
        m_batchTimer.start(kBatchDelayMs);
    }
}

void DriveNativeOverlayPlugin::sendStatesRequest(const QString &service,
                                                 const QStringList &paths,
                                                 quint64 generation)
{
    QDBusMessage message = QDBusMessage::createMethodCall(
        service, QString::fromLatin1(kObjectPath), QString::fromLatin1(kInterface),
        QStringLiteral("GetStates"));
    message.setAutoStartService(false);
    message << paths; // signature "as"

    for (const QString &path : paths) {
        m_inFlight.insert(path);
    }

    auto *watcher = new QDBusPendingCallWatcher(
        QDBusConnection::sessionBus().asyncCall(message, kQueryTimeoutMs), this);
    connect(watcher, &QDBusPendingCallWatcher::finished, this,
            [this, service, paths, generation](QDBusPendingCallWatcher *call) {
                QDBusPendingReply<QString> reply = *call;
                call->deleteLater();
                if (reply.isError()) {
                    applyStatesReply(service, paths, generation, QString(), true);
                    return;
                }
                applyStatesReply(service, paths, generation, reply.value(), false);
            });
}

void DriveNativeOverlayPlugin::applyStatesReply(const QString &service,
                                                const QStringList &paths,
                                                quint64 generation,
                                                const QString &json,
                                                bool failed)
{
    for (const QString &path : paths) {
        m_inFlight.remove(path);
    }

    auto serviceIt = m_services.find(service);
    if (serviceIt == m_services.end()) {
        return;
    }
    MountService &mount = *serviceIt;
    mount.activeRequests = std::max(0, mount.activeRequests - 1);

    if (!mount.ownerPresent || mount.root.isEmpty() || mount.generation != generation) {
        // The mount changed while the request was in flight; results are stale.
        return;
    }

    bool parsed = false;
    QHash<QString, QJsonObject> entries;
    if (!failed && !json.isEmpty()) {
        QJsonParseError parseError{};
        const QJsonDocument document = QJsonDocument::fromJson(json.toUtf8(), &parseError);
        if (parseError.error == QJsonParseError::NoError && document.isObject()) {
            const QJsonObject object = document.object();
            const QJsonValue entriesValue = object.value(QStringLiteral("entries"));
            if (object.value(QStringLiteral("schema")).toInt(-1) == kSchemaVersion
                && entriesValue.isArray()) {
                parsed = true;
                const QJsonArray array = entriesValue.toArray();
                for (const QJsonValue &value : array) {
                    if (!value.isObject()) {
                        continue;
                    }
                    const QJsonObject entry = value.toObject();
                    const QString path = QDir::cleanPath(entry.value(QStringLiteral("path")).toString());
                    if (!path.startsWith(QLatin1Char('/'))) {
                        continue;
                    }
                    entries.insert(path, entry);
                }
            }
        }
    }

    const qint64 now = nowMs();
    const QString root = mount.root;
    QVector<QPair<QString, QStringList>> changed;

    for (const QString &path : paths) {
        if (!isUnderRoot(path, root)) {
            continue;
        }

        QStringList overlays;
        bool isError = false;

        if (!parsed) {
            // Timeout, service error or a malformed payload: show the error
            // emblem and retry after kErrorRetryMs.
            isError = true;
        } else {
            const auto entryIt = entries.constFind(path);
            if (entryIt == entries.cend()) {
                // The daemon did not answer for this path (not mounted, gone).
                isError = true;
            } else {
                const QJsonObject entry = *entryIt;
                const QJsonValue errorValue = entry.value(QStringLiteral("error"));
                const bool hasError =
                    !errorValue.isNull() && !errorValue.isUndefined()
                    && !(errorValue.isString() && errorValue.toString().isEmpty());
                if (hasError) {
                    isError = true;
                } else {
                    const QString icon =
                        statusToIcon(entry.value(QStringLiteral("status")).toString());
                    if (icon.isEmpty()) {
                        // Unknown future status: same fallback as the Nemo
                        // provider (STATES.get(..., "drive-native-error")).
                        isError = true;
                    } else {
                        overlays = QStringList{icon};
                    }
                }
            }
        }

        if (isError) {
            overlays = QStringList{QString::fromLatin1(kIconError)};
        }

        const auto old = m_cache.constFind(path);
        const QStringList previous = old != m_cache.cend() ? old->overlays : QStringList();
        CacheEntry entry;
        entry.service = service;
        entry.overlays = overlays;
        entry.fetchedAtMs = now;
        entry.error = isError;
        entry.stale = false;
        m_cache.insert(path, entry);

        if (previous != overlays) {
            changed.append({path, overlays});
        }

        // A mount root may have appeared/changed while this reply was in
        // flight; ask the daemon that currently owns the path.
        const QString owner = serviceForPath(path);
        if (!owner.isEmpty() && owner != service) {
            enqueuePath(path, owner);
        }
    }

    evictCacheIfNeeded();

    // Emit only after all bookkeeping is done: Dolphin calls getOverlays()
    // back synchronously from the signal.
    for (const auto &pair : changed) {
        qCDebug(lcDriveNativeDolphin) << "overlay" << pair.first << pair.second;
        Q_EMIT overlaysChanged(QUrl::fromLocalFile(pair.first), pair.second);
    }
}

void DriveNativeOverlayPlugin::refreshStaleEntries()
{
    if (m_cache.isEmpty()) {
        return;
    }

    const qint64 now = nowMs();
    QVector<QPair<qint64, QString>> candidates;
    candidates.reserve(m_cache.size());
    for (auto it = m_cache.cbegin(); it != m_cache.cend(); ++it) {
        const CacheEntry &entry = it.value();
        const QString owner = serviceForPath(it.key());
        if (owner.isEmpty()) {
            continue;
        }
        const bool ownerChanged = entry.service != owner;
        const qint64 age = now - entry.fetchedAtMs;
        const bool expired = entry.error ? age > kErrorRetryMs : age > kFreshMs;
        if (!entry.stale && !expired && !ownerChanged) {
            continue;
        }
        const auto service = m_services.constFind(owner);
        if (service == m_services.cend() || !service->ownerPresent
            || !isUnderRoot(it.key(), service->root)) {
            continue;
        }
        const auto seen = m_seenPaths.constFind(it.key());
        const qint64 lastAsked = seen != m_seenPaths.cend() ? seen.value() : 0;
        candidates.append({lastAsked, it.key()});
    }

    // Refresh the paths the user looked at most recently first; the rest is
    // caught by the next tick.
    std::sort(candidates.begin(), candidates.end(),
              [](const QPair<qint64, QString> &left, const QPair<qint64, QString> &right) {
                  return left.first > right.first;
              });

    const qsizetype budget = std::min<qsizetype>(candidates.size(), kRefreshBudgetPerTick);
    for (qsizetype i = 0; i < budget; ++i) {
        const auto cached = m_cache.constFind(candidates.at(i).second);
        if (cached == m_cache.cend()) {
            continue;
        }
        const QString owner = serviceForPath(cached.key());
        enqueuePath(cached.key(), owner.isEmpty() ? cached->service : owner);
    }
}

/* ------------------------------------------------------------------------- */
/* Cache bookkeeping                                                         */
/* ------------------------------------------------------------------------- */

void DriveNativeOverlayPlugin::clearServiceCache(const QString &name, bool notify)
{
    QVector<QPair<QString, QStringList>> removed;
    for (auto it = m_cache.begin(); it != m_cache.end();) {
        if (it->service != name) {
            ++it;
            continue;
        }
        if (notify && !it->overlays.isEmpty()) {
            removed.append({it.key(), it->overlays});
        }
        it = m_cache.erase(it);
    }

    for (auto it = m_pending.begin(); it != m_pending.end();) {
        if (it.value() == name) {
            it = m_pending.erase(it);
        } else {
            ++it;
        }
    }

    for (const auto &pair : removed) {
        Q_EMIT overlaysChanged(QUrl::fromLocalFile(pair.first), QStringList());
    }
}

void DriveNativeOverlayPlugin::evictCacheIfNeeded()
{
    if (m_cache.size() <= kMaxCacheEntries) {
        return;
    }

    QVector<QPair<qint64, QString>> order;
    order.reserve(m_cache.size());
    for (auto it = m_cache.cbegin(); it != m_cache.cend(); ++it) {
        order.append({it->fetchedAtMs, it.key()});
    }
    std::sort(order.begin(), order.end());

    const qsizetype removeCount = m_cache.size() - kMaxCacheEntries + kMaxCacheEntries / 8;
    for (qsizetype i = 0; i < removeCount && i < order.size(); ++i) {
        m_cache.remove(order.at(i).second);
    }
}

/* ------------------------------------------------------------------------- */
/* Timers / signals                                                          */
/* ------------------------------------------------------------------------- */

void DriveNativeOverlayPlugin::onStatusChanged(qulonglong revision)
{
    Q_UNUSED(revision);
    if (!m_signalTimer.isActive()) {
        m_signalTimer.start(kSignalDebounceMs);
    }
}

void DriveNativeOverlayPlugin::onStatusChanged2(qulonglong fromRevision,
                                                qulonglong toRevision,
                                                const QString &epoch,
                                                bool reset,
                                                bool overviewChanged,
                                                const QString &changesJson)
{
    Q_UNUSED(fromRevision);
    Q_UNUSED(toRevision);
    Q_UNUSED(epoch);
    Q_UNUSED(reset);
    Q_UNUSED(overviewChanged);
    Q_UNUSED(changesJson);
    // Re-querying the tracked paths is cheap and robust; a partial change list
    // is not required for overlay correctness.
    if (!m_signalTimer.isActive()) {
        m_signalTimer.start(kSignalDebounceMs);
    }
}

void DriveNativeOverlayPlugin::refreshAfterStatusSignal()
{
    for (auto it = m_cache.begin(); it != m_cache.end(); ++it) {
        it->stale = true;
    }
    refreshStaleEntries();

    const QStringList names = m_services.keys();
    for (const QString &name : names) {
        refreshOverview(name, true);
    }
}

void DriveNativeOverlayPlugin::runMaintenance()
{
    if (!m_started) {
        return;
    }

    if (!QDBusConnection::sessionBus().isConnected()) {
        qCDebug(lcDriveNativeDolphin) << "session bus disconnected";
        QTimer::singleShot(kBusRetryMs, this, [this] { startDiscovery(); });
        return;
    }

    // Re-list services if discovery has not found anything yet (name owner
    // tracking may be unavailable in exotic setups).
    if (m_services.isEmpty() && nowMs() >= m_nextDiscoveryAttemptMs) {
        listRunningServices();
    }

    const QStringList names = m_services.keys();
    for (const QString &name : names) {
        auto it = m_services.find(name);
        if (it == m_services.end()) {
            continue;
        }
        if (it->ownerPresent && it->root.isEmpty() && !it->overviewInFlight) {
            refreshOverview(name, true);
        }
    }

    refreshStaleEntries();
}

qint64 DriveNativeOverlayPlugin::nowMs() const
{
    return m_clock.isValid() ? m_clock.elapsed() : 0;
}

#include "drive_native_overlay.moc"
