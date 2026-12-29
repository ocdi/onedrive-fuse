// SPDX-License-Identifier: MIT
#pragma once

#include <QHash>
#include <QJsonArray>
#include <QJsonObject>
#include <QMap>
#include <QSet>
#include <QUrl>
#include <functional>

namespace OneDrive {
struct Mount {
    QString id, device, root;
    bool operator==(const Mount &) const = default;
    explicit operator bool() const { return !id.isEmpty(); }
    QString relative(const QString &path) const {
        return path == root ? "/" : path.mid(root.size());
    }
};
using Mounts = QHash<QString, Mount>;
Mounts parseMounts(const QByteArray &data);
Mounts mounts();
Mount locate(const Mounts &, QString path);
QString localPath(const QUrl &);
QString parentPath(const QString &);
QString label(const QString &state);
QStringList icons(const QString &state);
bool browserUrl(const QString &);

struct Status {
    Mount mount;
    QJsonValue revision = QJsonValue::Null;
    QJsonObject badges, hints;
    QString displayState(const QString &name) const {
        const auto state = badges.value(name).toString();
        return state == "online" && hints.value("offline").toBool() ? QStringLiteral("unavailable") : state;
    }
};
void status(QObject *owner, const Mount &, const QString &dir, const Status &previous,
            std::function<void(Status)> done, const QStringList &targets = {});
void exchange(QObject *owner, const Mount &, bool action, const QJsonArray &request,
              std::function<void(QByteArray)> done);

struct Selection {
    Mount mount;
    QString directory;
    QStringList paths;
    QSet<QString> folders;
    bool valid(const Mounts &) const;
};
using Commands = QMap<QString, QJsonArray>;
Commands commands(const Selection &, const Status &);
}
