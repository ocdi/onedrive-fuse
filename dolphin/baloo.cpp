// SPDX-License-Identifier: MIT
// Keep the configured PathList intact: balooctl exposes a normalized view
// which loses independent child exclusions when their parent is excluded.
#include <KConfig>
#include <KConfigGroup>
#include <QCoreApplication>
#include <QCryptographicHash>
#include <QDBusConnection>
#include <QDBusError>
#include <QDBusMessage>
#include <QDir>
#include <QFile>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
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

static bool update(const QSet<QString> &wanted, Leases &owned, bool &reload,
                   const QSet<QString> &removed = {})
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
    // Commit ownership together with the exclusion. Neither the path spelling
    // nor a leftover runtime lock file alone proves who added a rule.
    const auto ownerGroup = "OneDrive FUSE";
    const auto ownerKey = "managed exclusions";
    const auto previous = local.group(ownerGroup).readEntry(ownerKey, QStringList{});
    auto managed = previous;
    const auto id = [&dir](const QString &path) {
        return QString::fromLatin1(QCryptographicHash::hash((dir + '\n' + path).toUtf8(),
                                                           QCryptographicHash::Sha256).toHex());
    };
    const auto leaseName = [&runtime, &id](const QString &path) {
        return runtime + "/onedrive-fuse-baloo-" + id(path);
    };
    // A replacement helper has no descriptors for removals submitted while
    // its predecessor died. Never retire another live session's exclusion.
    // A previous removal may have reached disk without a reload.
    reload |= !removed.isEmpty();
    for (const auto &path : removed) {
        if (wanted.contains(path) || owned.contains(path) || !managed.contains(id(path)))
            continue;
        QFile lease(leaseName(path));
        if (!lease.open(QIODevice::ReadWrite))
            return false;
        if (flock(lease.handle(), LOCK_EX | LOCK_NB) != 0) {
            if (errno == EWOULDBLOCK)
                continue;
            return false;
        }
        entries.removeOne(path);
        managed.removeOne(id(path));
        lease.remove();
    }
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
        // The config lock serializes all lease changes. Downgrade immediately:
        // a later write failure must leave the original shared lease usable.
        const bool last = flock(fd, LOCK_EX | LOCK_NB) == 0;
        const int error = errno;
        if (flock(fd, LOCK_SH | LOCK_NB) != 0 || (!last && error != EWOULDBLOCK))
            return false;
        if (last && managed.removeOne(id(path)))
            entries.removeOne(path);
    }
    for (const auto &path : entries)
        excluded.insert(QDir::cleanPath(path));
    for (const auto &path : wanted) {
        const auto clean = QDir::cleanPath(path);
        if (included.contains(clean))
            continue;
        if (!next.contains(path)) {
            auto file = std::make_shared<QFile>(leaseName(path));
            if (!file->open(QIODevice::ReadWrite))
                return false;
            if (flock(file->handle(), LOCK_EX | LOCK_NB) == 0) {
                if (excluded.contains(clean) && (!entries.contains(path) || !managed.contains(id(path)))) {
                    managed.removeOne(id(path));
                    file->remove(); // Existing user exclusion, no other owner.
                    continue;
                }
                // The previous owner may have died between commit and reload.
                if (entries.contains(path))
                    reload = true;
            } else if (errno != EWOULDBLOCK) {
                return false;
            }
            if (flock(file->handle(), LOCK_SH | LOCK_NB) != 0)
                return false;
            next.insert(path, file);
        }
        if (!excluded.contains(clean)) {
            entries.append(path);
            if (!managed.contains(id(path)))
                managed.append(id(path));
        }
    }
    if (entries != original || managed != previous) {
        // KConfig::sync takes the same lock internally. Serialize a private
        // copy, then atomically publish it while holding the writer lock.
        QTemporaryDir temp(dir + "/.onedrive-baloo-XXXXXX");
        const auto staged = temp.filePath("baloofilerc");
        if (!temp.isValid() || (QFile::exists(fileName) && !QFile::copy(fileName, staged)))
            return false;
        KConfig copy(staged, KConfig::SimpleConfig);
        auto general = copy.group("General");
        if (managed.isEmpty())
            copy.group(ownerGroup).deleteEntry(ownerKey);
        else
            copy.group(ownerGroup).writeEntry(ownerKey, managed);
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
        reload = true;
    }
    for (auto it = owned.cbegin(); it != owned.cend(); ++it) {
        if (!next.contains(it.key()) && flock(it.value()->handle(), LOCK_EX | LOCK_NB) == 0)
            it.value()->remove();
    }
    owned = std::move(next);
    return true;
}

static bool notifyIndexer(bool &reload)
{
    if (!reload)
        return true;
    auto message = QDBusMessage::createMethodCall("org.kde.baloo", "/", "org.kde.baloo.main", "updateConfig");
    message.setAutoStartService(false);
    const auto reply = QDBusConnection::sessionBus().call(message, QDBus::Block, 350);
    // An absent indexer reads the file on startup. Otherwise keep an
    // unconfirmed reload pending even if the next request changes no paths.
    reload = reply.type() != QDBusMessage::ReplyMessage
        && QDBusError(reply).type() != QDBusError::ServiceUnknown
        && reply.errorName() != "org.freedesktop.DBus.Error.NameHasNoOwner";
    return !reload;
}

static bool parsePaths(const QJsonArray &values, QSet<QString> &result)
{
    for (const auto &value : values) {
        const auto path = value.toString();
        if (!QDir::isAbsolutePath(path) || path == "/" || QDir::cleanPath(path) != path)
            return false;
        if (path.contains('$'))
            continue;
        // Baloo normalizes /./, but an ordinary replacement saved by KDE
        // has a different spelling and must survive cleanup.
        result.insert(path + "/./");
    }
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
    bool reload = false;
    std::string line;
    while (std::getline(std::cin, line)) {
        const auto doc = QJsonDocument::fromJson(QByteArray::fromStdString(line));
        const auto object = doc.object();
        if (!doc.isArray() && !(object.value("wanted").isArray() && object.value("removed").isArray()))
            break;
        const auto paths = doc.isArray() ? doc.array() : object.value("wanted").toArray();
        QSet<QString> wanted, removed;
        if (!parsePaths(paths, wanted) || !parsePaths(object.value("removed").toArray(), removed))
            return update({}, owned, reload) && notifyIndexer(reload) ? 1 : 2;
        const bool saved = update(wanted, owned, reload, removed);
        std::cout << (!saved ? '-' : notifyIndexer(reload) ? '+' : '?') << std::flush;
    }
    // Three 500 ms lock attempts fit inside the mount's two-second deadline.
    for (int attempt = 0; attempt < 3; ++attempt) {
        if (owned.isEmpty() || update({}, owned, reload))
            return notifyIndexer(reload) ? 0 : 3;
    }
    return 1;
}
