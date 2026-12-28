// SPDX-License-Identifier: MIT
// Keep the configured PathList intact: balooctl exposes a normalized view
// which loses independent child exclusions when their parent is excluded.
#include <KConfig>
#include <KConfigGroup>
#include <QCoreApplication>
#include <QCryptographicHash>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QLockFile>
#include <QMap>
#include <QRegularExpression>
#include <QSaveFile>
#include <QSet>
#include <QStandardPaths>
#include <QTemporaryDir>
#include <csignal>
#include <iostream>
#include <memory>
#include <sys/file.h>

// One shared lock per managed path. Overlapping mounts can use the same
// location while an older detached session is finishing uploads. All lock
// transitions take place under the configuration lock below.
using Leases = QMap<QString, std::shared_ptr<QFile>>;

static bool update(const QSet<QString> &wanted, Leases &owned)
{
    const auto dir = QStandardPaths::writableLocation(QStandardPaths::GenericConfigLocation);
    if (!QDir().mkpath(dir))
        return false;
    const auto fileName = dir + "/baloofilerc";
    QLockFile lock(fileName + ".lock");
    if (!lock.tryLock(500))
        return false;
    if (QFileInfo(fileName).isSymLink())
        return false;

    KConfig config("baloofilerc", KConfig::NoGlobals);
    KConfigGroup group(&config, "General");
    const auto key = "exclude folders";
    // KConfig expands variables before splitting PathLists. Writing those
    // values back would permanently substitute this process's environment.
    const auto raw = group.readEntryUntranslated(key);
    if (group.isEntryImmutable(key) || QDir::homePath().contains(',') || QDir::homePath().contains('\\') ||
        raw.contains(QRegularExpression(QStringLiteral(R"(\$(?!HOME/))"))))
        return false;
    const auto runtime = QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation);
    if (runtime.isEmpty())
        return false;
    const auto original = group.readPathEntry(key, QStringList{});
    // Avoid shadowing inherited exclusions with a permanent user override.
    KConfig local(fileName, KConfig::SimpleConfig);
    if (group.hasKey(key) && !local.group("General").hasKey(key))
        return false;
    // Empty and deleted overrides suppress system defaults. KConfig hides
    // deletion markers, so check the source before treating the key as absent.
    if (original.isEmpty() && QFile::exists(fileName)) {
        QFile source(fileName);
        if (!source.open(QIODevice::ReadOnly) || source.readAll().contains("exclude folders")
            || source.error() != QFileDevice::NoError)
            return false;
    }
    auto entries = original;
    QSet<QString> included, excluded;
    for (const auto &path : group.readPathEntry("folders", QStringList{QDir::homePath()}))
        included.insert(QDir::cleanPath(path));
    Leases next = owned;
    for (auto it = owned.cbegin(); it != owned.cend(); ++it) {
        const auto &path = it.key();
        if (wanted.contains(path) && !included.contains(QDir::cleanPath(path)))
            continue;
        next.remove(path);
        const int fd = it.value()->handle();
        if (flock(fd, LOCK_EX | LOCK_NB) == 0) {
            entries.removeOne(path);
        } else if (errno != EWOULDBLOCK || flock(fd, LOCK_SH | LOCK_NB) != 0) {
            return false;
        }
    }
    for (const auto &path : entries)
        excluded.insert(QDir::cleanPath(path));
    for (const auto &path : wanted) {
        const auto clean = QDir::cleanPath(path);
        if (included.contains(clean))
            continue;
        if (!next.contains(path)) {
            const auto digest = QCryptographicHash::hash((dir + '\n' + path).toUtf8(), QCryptographicHash::Sha256).toHex();
            auto file = std::make_shared<QFile>(runtime + "/onedrive-fuse-baloo-" + digest);
            if (!file->open(QIODevice::ReadWrite))
                return false;
            if (flock(file->handle(), LOCK_EX | LOCK_NB) == 0) {
                if (excluded.contains(clean)) {
                    file->remove(); // Existing user exclusion, no other owner.
                    continue;
                }
            } else if (errno != EWOULDBLOCK) {
                return false;
            }
            if (flock(file->handle(), LOCK_SH | LOCK_NB) != 0)
                return false;
            next.insert(path, file);
        }
        if (!excluded.contains(clean))
            entries.append(path);
    }
    if (entries != original) {
        // KConfig::sync takes the same lock internally. Serialize a private
        // copy, then atomically publish it while holding the writer lock.
        QTemporaryDir temp(dir + "/.onedrive-baloo-XXXXXX");
        const auto staged = temp.filePath("baloofilerc");
        if (!temp.isValid() || (QFile::exists(fileName) && !QFile::copy(fileName, staged)))
            return false;
        KConfig copy(staged, KConfig::SimpleConfig);
        auto general = copy.group("General");
        if (entries.isEmpty())
            general.deleteEntry(key);
        else
            general.writePathEntry(key, entries);
        if (!copy.sync())
            return false;
        QFile input(staged);
        QSaveFile output(fileName);
        if (!input.open(QIODevice::ReadOnly) || !output.open(QIODevice::WriteOnly))
            return false;
        if (!output.setPermissions(QFile::ReadOwner | QFile::WriteOwner))
            return false;
        const auto bytes = input.readAll();
        if (input.error() != QFileDevice::NoError || output.write(bytes) != bytes.size() || !output.commit())
            return false;
        auto message = QDBusMessage::createMethodCall("org.kde.baloo", "/", "org.kde.baloo.main", "updateConfig");
        message.setAutoStartService(false);
        QDBusConnection::sessionBus().send(message);
    }
    for (auto it = owned.cbegin(); it != owned.cend(); ++it) {
        if (!next.contains(it.key()) && flock(it.value()->handle(), LOCK_EX | LOCK_NB) == 0)
            it.value()->remove();
    }
    owned = std::move(next);
    return true;
}

int main(int argc, char **argv)
{
    // A foreground mount and its helper receive terminal signals together.
    // Let the mount close the socket so we can still restore exclusions.
    std::signal(SIGINT, SIG_IGN);
    std::signal(SIGTERM, SIG_IGN);
    std::signal(SIGHUP, SIG_IGN);
    std::signal(SIGPIPE, SIG_IGN);
    QCoreApplication app(argc, argv);
    Leases owned;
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
            if (path.contains('$'))
                continue;
            wanted.insert(path + '/');
        }
        std::cout << (update(wanted, owned) ? '+' : '-') << std::flush;
    }
    // Three 500 ms lock attempts fit inside the mount's two-second deadline.
    for (int attempt = 0; attempt < 3; ++attempt) {
        if (owned.isEmpty() || update({}, owned))
            return 0;
    }
    return 1;
}
