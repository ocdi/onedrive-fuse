// SPDX-License-Identifier: MIT
#include "client.h"
#include <QDir>
#include <QFile>
#include <QJsonDocument>
#include <QRegularExpression>
#include <QSet>
#include <QSocketNotifier>
#include <QTimer>
#include <cerrno>
#include <cstring>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

namespace OneDrive {
Mounts parseMounts(const QByteArray &data)
{
    Mounts result;
    struct Node { QByteArray id, parent; };
    QHash<QString, Node> tree;
    const auto owner = "user_id=" + QByteArray::number(getuid());
    for (const auto &line : data.split('\n')) {
        const auto fields = line.split(' ');
        const auto sep = fields.indexOf("-", 6);
        if (sep < 6 || fields.size() < sep + 4)
            continue;
        auto raw = fields[4];
        if (!raw.startsWith('/'))
            continue;
        raw.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
        const auto root = QString::fromUtf8(raw);
        // Keep unrelated, stacked and nested mounts as boundaries.
        const bool unique = root.toUtf8() == raw && !tree.contains(root);
        tree.insert(root, unique ? Node{fields[0], fields[1]} : Node{});
        const bool ours = unique && fields[3] == "/" &&
            fields[sep + 1] == "fuse" && fields[sep + 2] == "onedrive-fuse" &&
            fields[sep + 3].split(',').contains(owner);
        result.insert(root, ours ? Mount{fields[0], fields[2], root} : Mount{});
    }
    // An overmount can hide an entire subtree while the old mounts still
    // appear in mountinfo. Every enclosing boundary must be the actual parent.
    for (auto it = result.begin(); it != result.end(); ++it) {
        if (!it.value())
            continue;
        auto path = it.key();
        auto node = tree.value(path);
        while (path != "/") {
            do {
                path = parentPath(path);
            } while (path != "/" && !tree.contains(path));
            const auto enclosing = tree.value(path);
            if (enclosing.id.isEmpty() || enclosing.id != node.parent) {
                it.value() = {};
                break;
            }
            node = enclosing;
        }
    }
    return result;
}

Mounts mounts()
{
    QFile file("/proc/self/mountinfo");
    return file.open(QIODevice::ReadOnly) ? parseMounts(file.readAll()) : Mounts{};
}

QString parentPath(const QString &path)
{
    return path.left(qMax<qsizetype>(1, path.lastIndexOf('/')));
}

Mount locate(const Mounts &table, QString path)
{
    while (path.size() > 1) {
        const auto it = table.constFind(path);
        if (it != table.cend())
            return *it;
        path = parentPath(path);
    }
    return {};
}

QString localPath(const QUrl &url)
{
    if (!url.isLocalFile() || !url.authority().isEmpty() || url.hasQuery() || url.hasFragment())
        return {};
    const auto path = url.toLocalFile();
    if (!path.startsWith('/') || path.contains(QChar::Null) || QDir::cleanPath(path) != path ||
        QUrl::fromLocalFile(path) != url)
        return {};
    return path;
}

struct Badge { QString icon, text; };
static const QHash<QString, Badge> badges = {
    {"online", {"cloud", "Online only"}},
    {"unavailable", {"cloud-offline", "Unavailable offline"}},
    {"cached", {"downloaded", "Fully downloaded"}},
    {"empty", {"downloaded", "Empty file"}},
    {"pinned", {"pinned", "Pinned offline"}},
    {"partial", {"partial", "Partially downloaded"}},
    {"downloading", {"downloading", "Downloading for offline use"}},
    {"some", {"partial", "Some downloaded · rest unknown"}},
    {"unknown", {"unknown", "Availability unknown"}},
    {"snapshot", {"unknown", "Pinned snapshot · contents unknown"}},
    {"pending", {"pending", "Pending sync"}},
    {"locked", {"locked", "Locked online"}},
    {"editing", {"", "Editing"}},
    {"conflict", {"warning", "Conflict"}},
    {"interrupted", {"warning", "Interrupted edit"}},
    {"local", {"", "Local only"}},
};

QString label(const QString &state)
{
    return badges.value(state, {"", "Status unavailable"}).text;
}

QStringList icons(const QString &state)
{
    const auto icon = badges.value(state).icon;
    return icon.isEmpty() ? QStringList{} : QStringList{"onedrive-dolphin-" + icon};
}

bool browserUrl(const QString &link)
{
    static const QRegularExpression supported(
        R"(\Ahttps://(?:onedrive\.live\.com|[a-zA-Z0-9-]+\.sharepoint\.com)(?:[/?][^\\#\s\x00-\x1f]*)?\z)");
    const QUrl url(link, QUrl::StrictMode);
    if (link.toUtf8().size() > 8192 || !supported.match(link).hasMatch() || !url.isValid())
        return false;
    // Match the mount's browser link allowlist (src/online.rs). Never open
    // download capabilities, OAuth tokens or arbitrary sharing parameters.
    const auto query = link.section('?', 1);
    if (query.isEmpty())
        return true;
    const bool document = url.host().endsWith(".sharepoint.com") &&
        url.path().endsWith("/_layouts/15/doc.aspx", Qt::CaseInsensitive);
    for (const auto &part : query.split('&')) {
        const auto sep = part.indexOf('=');
        if (sep <= 0)
            return false;
        const auto key = part.left(sep).toLower();
        const auto value = part.mid(sep + 1);
        if (key == "cid" || key == "id" || key == "resid" || key == "rootfolder" || key == "viewid")
            continue;
        if (document && ((key == "sourcedoc" || key == "file") && !value.isEmpty()))
            continue;
        if (document && key == "action" && (value == "default" || value == "view" || value == "edit"))
            continue;
        if (document && key == "mobileredirect" && (value == "true" || value == "false"))
            continue;
        return false;
    }
    return true;
}

// Linux abstract sockets. Never send a path before authenticating the peer.
class Request final : public QObject {
    int fd = -1;
    QByteArray data;
    std::function<void(QByteArray)> done;
    QSocketNotifier *reader = nullptr;
    QTimer timer;

    void finish(bool ok)
    {
        timer.stop();
        if (reader)
            reader->setEnabled(false);
        deleteLater();
        auto callback = std::move(done);
        callback(ok ? std::move(data) : QByteArray{});
    }

    void receive()
    {
        char buf[65536];
        const auto n = recv(fd, buf, sizeof(buf), 0);
        if (n < 0 && (errno == EAGAIN || errno == EINTR))
            return;
        if (n <= 0 || data.size() + n > 8 * 1024 * 1024)
            return finish(n == 0);
        data.append(buf, n);
    }

public:
    Request(QObject *owner, std::function<void(QByteArray)> callback)
        : QObject(owner), done(std::move(callback)) {}
    ~Request() override
    {
        if (reader)
            reader->setEnabled(false);
        if (fd >= 0)
            close(fd);
    }

    void start(const Mount &mount, bool action, const QByteArray &payload)
    {
        const auto name = QString("onedrive-fuse.%1.v1.%2.%3")
            .arg(action ? "actions" : "status").arg(getuid()).arg(mount.device).toUtf8();
        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (!mount || name.size() >= qsizetype(sizeof(addr.sun_path)) || payload.size() > 32768)
            return finish(false);
        memcpy(addr.sun_path + 1, name.constData(), name.size());
        fd = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        ucred peer{};
        socklen_t size = sizeof(peer);
        if (fd < 0 || ::connect(fd, reinterpret_cast<sockaddr *>(&addr),
                                offsetof(sockaddr_un, sun_path) + 1 + name.size()) ||
            getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &peer, &size) || size != sizeof(peer) ||
            peer.uid != getuid() || send(fd, payload.constData(), payload.size(), MSG_NOSIGNAL) != payload.size() ||
            shutdown(fd, SHUT_WR))
            return finish(false);
        reader = new QSocketNotifier(fd, QSocketNotifier::Read, this);
        connect(reader, &QSocketNotifier::activated, this, [this] { receive(); });
        connect(&timer, &QTimer::timeout, this, [this] { finish(false); });
        timer.start(action ? 86400000 : 1000);
    }
};

void exchange(QObject *owner, const Mount &mount, bool action, const QJsonArray &request,
              std::function<void(QByteArray)> done)
{
    auto client = new Request(owner, std::move(done));
    client->start(mount, action, QJsonDocument(request).toJson(QJsonDocument::Compact));
}

void status(QObject *owner, const Mount &mount, const QString &dir, const Status &previous,
            std::function<void(Status)> done, const QStringList &targets)
{
    const auto path = mount.relative(dir);
    const Status old = previous.mount == mount ? previous : Status{};
    QJsonArray request{path, old.revision, true};
    if (!targets.isEmpty()) {
        QJsonArray names;
        for (const auto &target : targets)
            names.append(target.section('/', -1));
        request.append(names);
        if (QJsonDocument(request).toJson(QJsonDocument::Compact).size() > 32768)
            request.removeLast(); // Still show a read-only status list.
    }
    exchange(owner, mount, false, request, [=](const QByteArray &data) {
        const auto reply = QJsonDocument::fromJson(data).array();
        if (reply.size() == 2 && reply[1].isNull() && old.mount && reply[0] == old.revision)
            return done(old);
        if (reply.size() != 3 || !reply[0].isDouble() || !reply[1].isObject() ||
            reply[2].toObject().value("directory").toString() != path)
            return done({});
        done({mount, reply[0], reply[1].toObject(), reply[2].toObject()});
    });
}

bool Selection::valid(const Mounts &table) const
{
    if (!mount || paths.isEmpty() || paths.size() > 256 || locate(table, directory) != mount)
        return false;
    for (const auto &path : paths) {
        if (parentPath(path) != directory || locate(table, path) != mount ||
            path == mount.root || path != localPath(QUrl::fromLocalFile(path)))
            return false;
    }
    return true;
}

Commands commands(const Selection &selection, const Status &current)
{
    Commands result;
    const auto &h = current.hints;
    const auto shortcuts = h.value("shortcuts").toObject();
    if (!current.mount || current.mount != selection.mount || h.value("local").toBool(true) ||
        shortcuts.value("inside").isObject() || shortcuts.value("catalog").toBool())
        return {};
    const bool online = !h.value("offline").toBool(true);
    for (const auto &path : selection.paths) {
        const auto name = path.mid(path.lastIndexOf('/') + 1);
        const auto state = current.badges.value(name).toString();
        if (!badges.contains(state) || state == "local" || shortcuts.value("links").toObject().contains(name) ||
            (name == ".shared-dest" && shortcuts.value("root").toBool()))
            return {};
        const auto relative = current.mount.relative(path);
        const bool folder = selection.folders.contains(path);
        const bool pinned = h.value("pins").toArray().contains(name);
        const bool blocked = h.value("blocked_pins").toArray().contains(name);
        if (pinned && !blocked)
            result["unpin"].append(relative);
        if (folder && selection.paths.size() == 1 && h.value("search_exclusions").isArray()
            && h.value("search_folders").toArray().contains(name)) {
            if (h.value("search_exclusions").toArray().contains(name))
                result["removeexclusion"].append(relative);
            else if (!h.value("search_inherited").toBool())
                result["excludeindex"].append(relative);
        }
        if (!online)
            continue;
        if (state == "conflict")
            result["review"].append(relative);
        if (selection.paths.size() == 1)
            result["view"].append(relative);
        if (state == "conflict" || state == "pending" || state == "locked" ||
            state == "editing" || state == "interrupted" || state == "downloading")
            continue;
        if (!blocked) {
            if (state != "pinned" || h.value("retry_pins").toArray().contains(name))
                result["pin"].append(relative);
            else if (folder && pinned)
                result["refresh"].append(relative);
            else if (folder && h.value("inherited").toBool())
                result["separate"].append(relative);
        }
        const bool protectedByPin = h.value("protected_by_pin").toBool(h.value("inherited").toBool(true));
        if (!pinned && !protectedByPin && (!blocked || h.value("replacements").toArray().contains(name)) &&
            (folder || state == "cached" || state == "partial"))
            result["free"].append(relative);
    }
    return result;
}
}
