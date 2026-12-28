// SPDX-License-Identifier: MIT
// Keep the configured PathList intact: balooctl exposes a normalized view
// which loses independent child exclusions when their parent is excluded.
#include <KConfig>
#include <KConfigGroup>
#include <QCoreApplication>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDir>
#include <QJsonArray>
#include <QJsonDocument>
#include <QLockFile>
#include <QSet>
#include <QStandardPaths>
#include <csignal>
#include <iostream>

static bool update(const QSet<QString> &wanted, QSet<QString> &owned)
{
    const auto dir = QStandardPaths::writableLocation(QStandardPaths::GenericConfigLocation);
    if (!QDir().mkpath(dir))
        return false;
    QLockFile lock(dir + "/onedrive-fuse-baloo.lock");
    if (!lock.tryLock(1000))
        return false;

    KConfig config("baloofilerc", KConfig::NoGlobals);
    KConfigGroup group(&config, "General");
    const auto key = "exclude folders";
    if (group.isEntryImmutable(key))
        return false;
    const auto original = group.readPathEntry(key, QStringList{});
    auto entries = original;
    QSet<QString> included, excluded;
    for (const auto &path : group.readPathEntry("folders", QStringList{QDir::homePath()}))
        included.insert(QDir::cleanPath(path));
    for (const auto &path : owned) {
        if (!wanted.contains(path) || included.contains(QDir::cleanPath(path)))
            entries.removeOne(path);
    }
    for (const auto &path : entries)
        excluded.insert(QDir::cleanPath(path));
    QSet<QString> next;
    for (const auto &path : wanted) {
        const auto clean = QDir::cleanPath(path);
        if (included.contains(clean))
            continue;
        if (!excluded.contains(clean)) {
            entries.append(path);
            next.insert(path);
        } else if (owned.contains(path) && entries.contains(path)) {
            next.insert(path);
        }
    }
    if (entries != original) {
        group.writePathEntry(key, entries);
        if (!config.sync())
            return false;
        auto message = QDBusMessage::createMethodCall("org.kde.baloo", "/", "org.kde.baloo.main", "updateConfig");
        message.setAutoStartService(false);
        QDBusConnection::sessionBus().send(message);
    }
    owned = next;
    return true;
}

int main(int argc, char **argv)
{
    // A foreground mount and its helper receive terminal signals together.
    // Let the mount close the socket so we can still restore exclusions.
    std::signal(SIGINT, SIG_IGN);
    std::signal(SIGHUP, SIG_IGN);
    std::signal(SIGPIPE, SIG_IGN);
    QCoreApplication app(argc, argv);
    QSet<QString> owned;
    std::string line;
    while (std::getline(std::cin, line)) {
        const auto doc = QJsonDocument::fromJson(QByteArray::fromStdString(line));
        if (!doc.isArray())
            break;
        QSet<QString> wanted;
        for (const auto &value : doc.array()) {
            const auto path = value.toString();
            if (!QDir::isAbsolutePath(path) || path == "/" || QDir::cleanPath(path) != path)
                return update({}, owned) ? 1 : 2;
            wanted.insert(path + '/');
        }
        if (!update(wanted, owned))
            break;
        std::cout << '+' << std::flush;
    }
    return owned.isEmpty() || update({}, owned) ? 0 : 1;
}
