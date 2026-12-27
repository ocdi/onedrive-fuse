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
        int idleSeconds = 0;

        QString state(const QString &name) const
        {
            return boundaries.contains(name) ? QString{} : snapshot.badges.value(name).toString();
        }
    };
    QHash<QString, Directory> directories;
    QHash<QString, QSet<QString>> candidates;
    QString clearing;
    QStringList recent;
    QQueue<QString> pending;
    QQueue<QString> changed;
    QTimer batch, refresh, publish;
    std::function<Mounts()> readMounts;
    int active = 0;

    void schedule()
    {
        if (!batch.isActive() && active < 4 && (!pending.isEmpty() || !candidates.isEmpty()))
            batch.start();
    }

    void forget(const QString &dir)
    {
        const auto entry = directories.take(dir);
        for (const auto &name : entry.names) {
            if (!entry.state(name).isEmpty())
                changed.enqueue(dir + "/" + name);
        }
        pending.removeAll(dir);
        recent.removeOne(dir);
        if (!changed.isEmpty() && !publish.isActive())
            publish.start();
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
        if (!locate(table, dir))
            forget(dir);
    }

    void fetch()
    {
        const auto table = readMounts();
        // Search results from outside OneDrive must not evict mounted tabs.
        for (auto i = candidates.begin(); i != candidates.end(); ++i) {
            if (!locate(table, i.key()))
                continue;
            if (directories.size() >= 48) {
                auto victim = std::find_if(recent.cbegin(), recent.cend(),
                    [this](const auto &key) { return !directories[key].busy; });
                if (victim == recent.cend())
                    break;
                const auto key = *victim;
                forget(key);
            }
            directories[i.key()].names = std::move(i.value());
            recent.append(i.key());
            pending.enqueue(i.key());
        }
        candidates.clear();
        while (active < 4 && !pending.isEmpty()) {
            const QString dir = pending.dequeue();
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
            status(this, mount, dir, it->snapshot, [this, dir, mount](Status next) {
                --active;
                const auto live = readMounts();
                if (locate(live, dir) != mount)
                    next = {};
                update(dir, live, next);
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
            for (const auto &dir : std::as_const(recent)) {
                auto &entry = directories[dir];
                // KIO doesn't notify us when a tab closes. Back off for
                // inactive directories while keeping idle views up to date.
                if (++entry.idleSeconds > 30 && entry.idleSeconds % 30 != 0)
                    continue;
                if (!entry.busy && !pending.contains(dir))
                    pending.enqueue(dir);
            }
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
                // Dolphin synchronously requests overlays again on this signal.
                // Don't immediately re-admit an evicted directory.
                if (it == directories.cend())
                    clearing = path;
                Q_EMIT overlaysChanged(QUrl::fromLocalFile(path), icons(state));
                clearing.clear();
            }
            if (changed.isEmpty())
                publish.stop();
        });
    }

    QStringList getOverlays(const QUrl &url) override
    {
        const auto path = localPath(url);
        if (path.isEmpty() || path == clearing || path.lastIndexOf('/') <= 0)
            return {};
        const auto dir = parentPath(path);
        const auto name = path.mid(dir.size() + 1);
        if (!directories.contains(dir)) {
            if (candidates.size() >= 1024 && !candidates.contains(dir))
                return {};
            auto &names = candidates[dir];
            if (names.size() < 50000)
                names.insert(name);
            schedule();
            return {};
        }
        if (recent.isEmpty() || recent.last() != dir) {
            recent.removeOne(dir);
            recent.append(dir);
        }
        auto &entry = directories[dir];
        entry.idleSeconds = 0;
        if (entry.names.size() >= 50000 && !entry.names.contains(name))
            return {};
        entry.names.insert(name);
        return icons(entry.state(name));
    }
};
}
