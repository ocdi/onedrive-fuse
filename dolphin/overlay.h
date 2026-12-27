// SPDX-License-Identifier: MIT
#pragma once

#include "client.h"
#include <KOverlayIconPlugin>
#include <QQueue>
#include <QTimer>
#include <algorithm>
#include <utility>

namespace OneDrive {
// Dolphin gives us URLs, not model lifetimes. Keep a bounded working set of
// recent directories and never retain a KFileItem or a view.
class Overlay : public KOverlayIconPlugin {
    struct Directory {
        QSet<QString> names;
        QSet<QString> boundaries;
        Status snapshot;
        bool busy = false;

        QString state(const QString &name) const
        {
            return boundaries.contains(name) ? QString{} : snapshot.badges.value(name).toString();
        }
    };
    QHash<QString, Directory> directories;
    QStringList recent;
    QSet<QString> pending;
    QQueue<QString> changed;
    QTimer batch, refresh, publish;
    std::function<Mounts()> readMounts;
    int active = 0;

    void schedule()
    {
        if (!batch.isActive() && active < 4 && !pending.isEmpty())
            batch.start();
    }

    void update(const QString &dir, const Mounts &table, const Status &current)
    {
        auto it = directories.find(dir);
        if (it == directories.end())
            return;
        it->busy = false;
        const auto &old = it->snapshot;
        // A nested mount can appear or disappear without changing the
        // underlying OneDrive directory's revision.
        QSet<QString> boundaries;
        for (auto i = table.cbegin(); i != table.cend(); ++i) {
            if (parentPath(i.key()) == dir)
                boundaries.insert(i.key().mid(dir.size() + 1));
        }
        if (current.mount && old.mount == current.mount && old.revision == current.revision &&
            boundaries == it->boundaries)
            return;
        for (const auto &name : std::as_const(it->names)) {
            const auto next = boundaries.contains(name) ? QString{} : current.badges.value(name).toString();
            if (it->state(name) != next)
                changed.enqueue(dir + "/" + name);
        }
        if (!changed.isEmpty() && !publish.isActive())
            publish.start();
        it->snapshot = current;
        it->boundaries = std::move(boundaries);
        if (!locate(table, dir)) {
            directories.erase(it);
            recent.removeOne(dir);
        }
    }

    void fetch()
    {
        const auto table = readMounts();
        while (active < 4 && !pending.isEmpty()) {
            const QString dir = *pending.begin();
            pending.remove(dir);
            auto it = directories.find(dir);
            if (it == directories.end() || it->busy)
                continue;
            const auto mount = locate(table, dir);
            if (!mount) {
                update(dir, table, {});
                continue;
            }
            it->busy = true;
            ++active;
            status(this, mount, dir, it->snapshot, [this, dir, table](Status next) {
                --active;
                update(dir, table, next);
                schedule();
            });
        }
    }

public:
    explicit Overlay(std::function<Mounts()> read = mounts) : readMounts(std::move(read))
    {
        batch.setSingleShot(true);
        batch.setInterval(16);
        connect(&batch, &QTimer::timeout, this, &Overlay::fetch);
        connect(&refresh, &QTimer::timeout, this, [this] {
            if (!changed.isEmpty())
                return;
            for (const auto &dir : std::as_const(recent))
                pending.insert(dir);
            schedule();
        });
        refresh.start(1000);
        connect(&publish, &QTimer::timeout, this, [this] {
            for (int n = 0; n < 128 && !changed.isEmpty(); ++n) {
                const auto path = changed.dequeue();
                const auto dir = parentPath(path);
                const auto it = directories.constFind(dir);
                const auto state = it == directories.cend() ? QString{} :
                    it->state(path.mid(dir.size() + 1));
                Q_EMIT overlaysChanged(QUrl::fromLocalFile(path), icons(state));
            }
            if (changed.isEmpty())
                publish.stop();
        });
    }

    QStringList getOverlays(const QUrl &url) override
    {
        const auto path = localPath(url);
        if (path.isEmpty() || path.lastIndexOf('/') <= 0)
            return {};
        const auto dir = parentPath(path);
        if (!directories.contains(dir)) {
            if (directories.size() >= 48) {
                auto victim = std::find_if(recent.begin(), recent.end(),
                    [this](const auto &key) { return !directories[key].busy; });
                if (victim == recent.end())
                    return {};
                pending.remove(*victim);
                directories.remove(*victim);
                recent.erase(victim);
            }
            pending.insert(dir);
            schedule();
        }
        if (recent.isEmpty() || recent.last() != dir) {
            recent.removeOne(dir);
            recent.append(dir);
        }
        auto &entry = directories[dir];
        const auto name = path.mid(dir.size() + 1);
        if (entry.names.size() < 50000)
            entry.names.insert(name);
        return icons(entry.state(name));
    }
};
}
