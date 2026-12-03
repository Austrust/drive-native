/*
 * SPDX-FileCopyrightText: 2026 Drive Native contributors
 * SPDX-License-Identifier: MIT
 *
 * Standalone verification harness for the Drive Native Dolphin overlay plugin.
 *
 * It is NOT installed and NOT shipped in the RPM.  It exists so the plugin can
 * be verified without launching Dolphin:
 *
 *   - QPluginLoader can load the shared object, the embedded metadata IID is
 *     correct and the instance can be cast to KOverlayIconPlugin.
 *   - getOverlays() is safe (empty, no crash, no block) when there is no
 *     session bus, no daemon, a non-local URL or a path outside any mount root.
 *   - With a real or fake daemon on the session bus: the first call returns
 *     empty, overlaysChanged() arrives asynchronously, and getOverlays()
 *     afterwards returns the expected emblem.
 *   - Optionally: the drive-native-* emblems resolve in the icon theme.
 *
 * Exit code 0 = PASS, 1 = FAIL.  Human-readable lines start with "HARNESS:".
 */

#include <KOverlayIconPlugin>

#include <QCommandLineOption>
#include <QCommandLineParser>
#include <QEventLoop>
#include <QFileInfo>
#include <QGuiApplication>
#include <QIcon>
#include <QJsonObject>
#include <QJsonValue>
#include <QPluginLoader>
#include <QStringList>
#include <QTimer>
#include <QUrl>

#include <cstdio>

namespace
{

constexpr auto kExpectedIid = "org.kde.overlayicon.drivenative";
constexpr int kDefaultWaitMs = 8000;

const QStringList kEmblems = {
    QStringLiteral("drive-native-local"),   QStringLiteral("drive-native-pinned"),
    QStringLiteral("drive-native-online"),  QStringLiteral("drive-native-pending"),
    QStringLiteral("drive-native-sync"),    QStringLiteral("drive-native-error"),
};

int g_failures = 0;

void report(bool ok, const QString &what)
{
    if (!ok) {
        ++g_failures;
    }
    std::fprintf(stderr, "HARNESS: %s %s\n", ok ? "PASS" : "FAIL", qPrintable(what));
}

void info(const QString &what)
{
    std::fprintf(stderr, "HARNESS: INFO %s\n", qPrintable(what));
}

QString joinOverlays(const QStringList &overlays)
{
    return overlays.isEmpty() ? QStringLiteral("<none>") : overlays.join(QLatin1Char(','));
}

/*! Parses "a,b" (one overlay set) or "a,b;c" (a sequence of sets). */
QList<QStringList> parseOverlaySequence(const QString &text)
{
    QList<QStringList> sequence;
    const QStringList events = text.split(QLatin1Char(';'));
    for (const QString &event : events) {
        QStringList overlays;
        const QStringList parts = event.split(QLatin1Char(','), Qt::SkipEmptyParts);
        for (const QString &part : parts) {
            const QString trimmed = part.trimmed();
            if (!trimmed.isEmpty()) {
                overlays.append(trimmed);
            }
        }
        sequence.append(overlays);
    }
    return sequence;
}

bool checkIconTheme(bool required)
{
    // Dolphin renders overlays with QIcon::fromTheme(name).pixmap(...)
    // (KStandardItemListWidget::drawOverlays), where the platform theme
    // (usually "breeze") falls back to "hicolor" for icons it does not
    // provide.  The drive-native emblems are installed by the main package in
    // hicolor/scalable/emblems, so verify the hicolor lookup (and an actual
    // render, which also exercises the SVG image plugin).
    // Headless runs (offscreen platform, no KDE platform theme) start with an
    // almost empty QIcon::themeSearchPaths(); in a real Plasma session the
    // platform theme / KIconLoader supply /usr/share/icons.  Add the standard
    // system icon directories explicitly so the check exercises the installed
    // files rather than the harness environment.
    QStringList iconPaths = QIcon::themeSearchPaths();
    bool forcedSearchPaths = false;
    for (const QString &standardPath : {QStringLiteral("/usr/share/icons"),
                                        QStringLiteral("/usr/local/share/icons")}) {
        if (QFileInfo::exists(standardPath) && !iconPaths.contains(standardPath)) {
            iconPaths.append(standardPath);
            forcedSearchPaths = true;
        }
    }
    if (forcedSearchPaths) {
        QIcon::setThemeSearchPaths(iconPaths);
        info(QStringLiteral("headless: added standard icon search paths %1")
                 .arg(iconPaths.join(QLatin1Char('|'))));
    }

    QStringList themes;
    const QString currentTheme = QIcon::themeName();
    if (!currentTheme.isEmpty()) {
        themes.append(currentTheme);
    }
    themes.append(QStringLiteral("hicolor"));
    themes.append(QStringLiteral("breeze"));

    QString workingTheme;
    for (const QString &theme : themes) {
        QIcon::setThemeName(theme);
        bool allPresent = true;
        bool allRender = true;
        for (const QString &name : kEmblems) {
            const QIcon icon = QIcon::fromTheme(name);
            const bool present = !icon.isNull();
            const bool renders = present && !icon.pixmap(QSize(16, 16), 1.0).isNull();
            if (!present) {
                allPresent = false;
            }
            if (!renders) {
                allRender = false;
            }
            std::fprintf(stderr, "HARNESS: ICON theme=%s %s=%s%s\n", qPrintable(theme),
                         qPrintable(name), present ? "present" : "missing",
                         present && !renders ? " (not renderable)" : "");
        }
        if (allPresent && allRender) {
            workingTheme = theme;
            break;
        }
    }
    if (!workingTheme.isEmpty()) {
        QIcon::setThemeName(workingTheme);
        info(QStringLiteral("drive-native emblems resolve and render in theme '%1'")
                 .arg(workingTheme));
    }
    const bool ok = !workingTheme.isEmpty();
    if (required) {
        report(ok, QStringLiteral("all drive-native emblems resolve in an icon theme"));
    } else {
        info(QStringLiteral("icon theme check informational only"));
    }
    return ok;
}

} // namespace

int main(int argc, char **argv)
{
    // The harness is headless; do not require X11/Wayland.
    if (!qEnvironmentVariableIsSet("QT_QPA_PLATFORM")) {
        qputenv("QT_QPA_PLATFORM", "offscreen");
    }

    QGuiApplication app(argc, argv);
    QCoreApplication::setApplicationName(QStringLiteral("dolphin-overlay-harness"));

    QCommandLineParser parser;
    parser.setApplicationDescription(
        QStringLiteral("Load and exercise the Drive Native Dolphin overlay plugin."));
    parser.addHelpOption();
    parser.addPositionalArgument(QStringLiteral("plugin"),
                                 QStringLiteral("absolute path to libdrive_native_dolphin.so"));

    QCommandLineOption pathOption(QStringLiteral("path"),
                                  QStringLiteral("local file path to query"),
                                  QStringLiteral("path"));
    QCommandLineOption expectOption(
        QStringLiteral("expect"),
        QStringLiteral("expected final overlays for --path, comma separated (\"\" = none)"),
        QStringLiteral("icons"));
    QCommandLineOption expectFirstOption(
        QStringLiteral("expect-first"),
        QStringLiteral("expected overlays of the very first (cache-only) call"),
        QStringLiteral("icons"));
    QCommandLineOption expectSequenceOption(
        QStringLiteral("expect-sequence"),
        QStringLiteral("expected overlaysChanged sequence, e.g. \"drive-native-sync;drive-native-local\""),
        QStringLiteral("sequence"));
    QCommandLineOption expectEmptyOption(
        QStringLiteral("expect-empty"),
        QStringLiteral("expect no overlay and no overlaysChanged event"));
    QCommandLineOption waitOption(QStringLiteral("wait-ms"),
                                  QStringLiteral("how long to wait for overlaysChanged (default %1)")
                                      .arg(kDefaultWaitMs),
                                  QStringLiteral("ms"),
                                  QString::number(kDefaultWaitMs));
    QCommandLineOption checkIconsOption(QStringLiteral("check-icons"),
                                        QStringLiteral("check that the drive-native-* emblems exist"));
    QCommandLineOption requireIconsOption(
        QStringLiteral("require-icons"),
        QStringLiteral("fail if a drive-native-* emblem is missing (use with --check-icons)"));
    QCommandLineOption repeatOption(QStringLiteral("repeat"),
                                    QStringLiteral("call getOverlays() N times to verify cache stability"),
                                    QStringLiteral("n"),
                                    QStringLiteral("1"));

    parser.addOption(pathOption);
    parser.addOption(expectOption);
    parser.addOption(expectFirstOption);
    parser.addOption(expectSequenceOption);
    parser.addOption(expectEmptyOption);
    parser.addOption(waitOption);
    parser.addOption(checkIconsOption);
    parser.addOption(requireIconsOption);
    parser.addOption(repeatOption);
    parser.process(app);

    const QStringList arguments = parser.positionalArguments();
    if (arguments.isEmpty()) {
        std::fprintf(stderr, "HARNESS: FAIL missing <plugin> argument (use --help)\n");
        return 1;
    }
    const QString pluginPath = arguments.constFirst();

    // 1. Load and inspect the plugin.
    QPluginLoader loader(pluginPath);
    const bool loaded = loader.load();
    report(loaded, QStringLiteral("QPluginLoader::load() %1").arg(pluginPath));
    if (!loaded) {
        std::fprintf(stderr, "HARNESS: loader error: %s\n", qPrintable(loader.errorString()));
        std::fprintf(stderr, "HARNESS: RESULT=FAIL\n");
        return 1;
    }

    const QJsonObject metadata = loader.metaData();
    const QString iid = metadata.value(QStringLiteral("IID")).toString();
    info(QStringLiteral("metadata IID=%1").arg(iid));
    report(iid == QLatin1String(kExpectedIid),
           QStringLiteral("embedded IID is %1").arg(QLatin1String(kExpectedIid)));

    QObject *instance = loader.instance();
    report(instance != nullptr,
           QStringLiteral("QPluginLoader::instance() created the plugin object"));
    if (!instance) {
        std::fprintf(stderr, "HARNESS: loader error: %s\n", qPrintable(loader.errorString()));
        std::fprintf(stderr, "HARNESS: RESULT=FAIL\n");
        return 1;
    }

    KOverlayIconPlugin *plugin = qobject_cast<KOverlayIconPlugin *>(instance);
    report(plugin != nullptr, QStringLiteral("instance casts to KOverlayIconPlugin"));
    if (!plugin) {
        std::fprintf(stderr, "HARNESS: RESULT=FAIL\n");
        return 1;
    }

    if (parser.isSet(checkIconsOption)) {
        checkIconTheme(parser.isSet(requireIconsOption));
    }

    // 2. No path: verify the plugin is inert when it has nothing to answer.
    if (!parser.isSet(pathOption)) {
        const QUrl outside = QUrl::fromLocalFile(QStringLiteral("/tmp/drive-native-harness-outside"));
        const QUrl network(QStringLiteral("smb://example.invalid/share/file.txt"));
        const QStringList first = plugin->getOverlays(outside);
        report(first.isEmpty(), QStringLiteral("no daemon/bus: getOverlays(local path) returns empty"));
        report(plugin->getOverlays(network).isEmpty(),
               QStringLiteral("non-local URL returns empty"));

        QEventLoop loop;
        QTimer::singleShot(750, &loop, &QEventLoop::quit);
        loop.exec();

        report(plugin->getOverlays(outside).isEmpty(),
               QStringLiteral("no daemon/bus: still empty after the event loop ran"));
        std::fprintf(stderr, "HARNESS: RESULT=%s\n", g_failures == 0 ? "PASS" : "FAIL");
        return g_failures == 0 ? 0 : 1;
    }

    // 3. Path mode: first call must be cache-only, then the signal must arrive.
    const int waitMs = parser.value(waitOption).toInt();
    const int repeat = std::max(1, parser.value(repeatOption).toInt());
    const QString path = parser.value(pathOption);
    if (!path.startsWith(QLatin1Char('/'))) {
        std::fprintf(stderr, "HARNESS: FAIL --path must be absolute\n");
        return 1;
    }

    const QUrl url = QUrl::fromLocalFile(path);
    const QStringList first = plugin->getOverlays(url);
    info(QStringLiteral("first getOverlays(%1) = %2").arg(path, joinOverlays(first)));
    if (parser.isSet(expectFirstOption)) {
        const QList<QStringList> expected = parseOverlaySequence(parser.value(expectFirstOption));
        report(first == expected.value(0),
               QStringLiteral("first call returned %1").arg(joinOverlays(expected.value(0))));
    }

    QList<QStringList> events;
    bool expectedSequenceMatched = false;
    const QList<QStringList> expectedSequence =
        parser.isSet(expectSequenceOption) ? parseOverlaySequence(parser.value(expectSequenceOption))
                                           : QList<QStringList>();

    QEventLoop loop;
    QObject::connect(
        plugin, &KOverlayIconPlugin::overlaysChanged, &loop,
        [&](const QUrl &changedUrl, const QStringList &overlays) {
            if (changedUrl != url) {
                return;
            }
            events.append(overlays);
            info(QStringLiteral("overlaysChanged(%1) = %2").arg(path, joinOverlays(overlays)));
            if (!expectedSequence.isEmpty()) {
                const bool prefixMatches =
                    events.size() <= expectedSequence.size()
                    && events.mid(0, events.size()) == expectedSequence.mid(0, events.size());
                if (!prefixMatches) {
                    loop.quit();
                    return;
                }
                if (events.size() == expectedSequence.size()) {
                    expectedSequenceMatched = true;
                    loop.quit();
                }
                return;
            }
            if (parser.isSet(expectOption)) {
                const QList<QStringList> expected =
                    parseOverlaySequence(parser.value(expectOption));
                if (overlays == expected.value(0)) {
                    loop.quit();
                }
            }
        });
    QTimer::singleShot(waitMs, &loop, &QEventLoop::quit);
    loop.exec();

    // 4. Evaluate the outcome.
    QStringList finalOverlays;
    for (int i = 0; i < repeat; ++i) {
        finalOverlays = plugin->getOverlays(url);
        if (i > 0 && finalOverlays != plugin->getOverlays(url)) {
            report(false, QStringLiteral("getOverlays() is stable across repeated calls"));
        }
    }
    info(QStringLiteral("final getOverlays(%1) = %2").arg(path, joinOverlays(finalOverlays)));

    if (parser.isSet(expectEmptyOption)) {
        report(first.isEmpty(), QStringLiteral("first call returned no overlay"));
        report(events.isEmpty(), QStringLiteral("no overlaysChanged event was emitted"));
        report(finalOverlays.isEmpty(), QStringLiteral("final call returned no overlay"));
    } else if (!expectedSequence.isEmpty()) {
        report(events == expectedSequence,
               QStringLiteral("overlaysChanged sequence was %1").arg(
                   [&] {
                       QStringList parts;
                       for (const QStringList &event : events) {
                           parts.append(event.join(QLatin1Char(',')));
                       }
                       return parts.join(QLatin1Char(';'));
                   }()));
        report(expectedSequenceMatched, QStringLiteral("expected sequence arrived within %1 ms").arg(waitMs));
    } else if (parser.isSet(expectOption)) {
        const QList<QStringList> expected = parseOverlaySequence(parser.value(expectOption));
        report(finalOverlays == expected.value(0),
               QStringLiteral("final overlays are %1").arg(joinOverlays(expected.value(0))));
    } else {
        info(QStringLiteral("no expectation given; observed events: %1").arg(events.size()));
    }

    std::fprintf(stderr, "HARNESS: RESULT=%s\n", g_failures == 0 ? "PASS" : "FAIL");
    return g_failures == 0 ? 0 : 1;
}
