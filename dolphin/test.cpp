// SPDX-License-Identifier: MIT
// No FUSE mount, account, display or real desktop sockets required.
#include "overlay.h"
#include <KAbstractFileItemActionPlugin>
#include <KFileItem>
#include <KFileItemListProperties>
#include <KPluginFactory>
#include <KPluginMetaData>
#include <QApplication>
#include <QDir>
#include <QElapsedTimer>
#include <QJsonDocument>
#include <QMenu>
#include <QMessageBox>
#include <QPluginLoader>
#include <QThread>
#include <atomic>
#include <sys/socket.h>
#include <sys/un.h>
#include <thread>
#include <unistd.h>

using namespace OneDrive;

#define CHECK(condition) do { if (!(condition)) qFatal("Check failed: %s at %d", #condition, __LINE__); } while (false)

static void until(std::function<bool()> ready)
{
    QElapsedTimer clock;
    clock.start();
    while (!ready()) {
        CHECK(clock.elapsed() < 6000);
        QCoreApplication::processEvents();
        QThread::msleep(1);
    }
}

static void plugins()
{
    const auto dir = QCoreApplication::applicationDirPath();
    QPluginLoader overlay(dir + "/onedrivefuseoverlay.so");
    CHECK(qobject_cast<KOverlayIconPlugin *>(overlay.instance()));
    const KPluginMetaData metadata(dir + "/onedrivefuseactions.so");
    CHECK(metadata.mimeTypes().contains("inode/directory"));
    CHECK(metadata.mimeTypes().contains("application/octet-stream"));
    auto actions = KPluginFactory::instantiatePlugin<KAbstractFileItemActionPlugin>(metadata);
    CHECK(actions);
    delete actions.plugin;
}

static void selection()
{
    const auto uid = QByteArray::number(getuid());
    const auto table = parseMounts(
        "1 0 0:1 / / rw - ext4 x rw\n"
        "2 1 0:2 / /My\\040Drive rw - fuse onedrive-fuse rw,user_id=" + uid + "\n"
        "3 1 0:3 / /Other rw - fuse onedrive-fuse rw,user_id=" + uid + "\n"
        "4 2 0:4 / /My\\040Drive/bind rw - tmpfs x rw\n"
        "5 1 0:5 / /Foreign rw - fuse onedrive-fuse rw,user_id=999" + uid + "\n"
        "6 1 0:6 / /Stacked rw - fuse onedrive-fuse rw,user_id=" + uid + "\n"
        "7 1 0:7 / /Stacked rw - fuse onedrive-fuse rw,user_id=" + uid + "\n");
    const auto mount = locate(table, "/My Drive/sub");
    CHECK(mount.device == "0:2");
    CHECK(locate(table, "/Other/file").device == "0:3");
    CHECK(!locate(table, "/Foreign/file"));
    CHECK(!locate(table, "/Stacked/file"));
    CHECK(!locate(table, "/My Drive/bind/hidden"));
    CHECK(!locate(table, "/My Drive2"));
    CHECK(localPath(QUrl("file://server/share/file")).isEmpty());
    CHECK(localPath(QUrl("file:///Other/../path")).isEmpty());
    CHECK(localPath(QUrl("https://example.invalid/")).isEmpty());
    Selection pick{mount, mount.root, {"/My Drive/a", "/My Drive/b", "/My Drive/c"}, {}};
    CHECK(pick.valid(table));
    CHECK(!pick.valid({}));
    auto replaced = table;
    replaced[mount.root].id = "9";
    CHECK(!pick.valid(replaced));
    auto mixed = pick;
    mixed.paths.append("/Other/d");
    CHECK(!mixed.valid(table));
    mixed = pick;
    mixed.paths.append("/My Drive/bind");
    CHECK(!mixed.valid(table));
    Status current{mount, 1, {{"a", "cached"}, {"b", "pinned"}, {"c", "conflict"}},
                   {{"offline", false}, {"local", false}, {"pins", QJsonArray{"b"}}, {"inherited", false}}};
    auto result = commands(pick, current);
    CHECK(result.value("free") == QJsonArray{"/a"});
    CHECK(result.value("pin") == QJsonArray{"/a"});
    CHECK(result.value("unpin") == QJsonArray{"/b"});
    CHECK(result.value("review") == QJsonArray{"/c"});
    CHECK(!result.contains("view"));
    current.hints["offline"] = true;
    CHECK(commands(pick, current).keys() == QStringList{"unpin"});
    current.hints["offline"] = false;
    current.hints["inherited"] = true;
    CHECK(!commands(pick, current).contains("free"));
    current.badges["c"] = "local";
    CHECK(commands(pick, current).isEmpty());
    pick.paths = {"/My Drive/a"};
    CHECK(commands(pick, current).contains("view"));
    for (const auto &state : {"pending", "locked", "editing", "conflict", "interrupted", "downloading"}) {
        current.badges["a"] = state;
        CHECK(!commands(pick, current).contains("pin"));
        CHECK(!commands(pick, current).contains("free"));
    }
    current.hints["shortcuts"] = QJsonObject{{"links", QJsonObject{{"a", QJsonObject{}}}}};
    CHECK(commands(pick, current).isEmpty());
    CHECK(browserUrl("https://tenant.sharepoint.com/docs"));
    CHECK(browserUrl("https://onedrive.live.com/?id=x"));
    CHECK(browserUrl("https://example.sharepoint.com/_layouts/15/Doc.aspx?sourcedoc=x&action=view"));
    CHECK(!browserUrl("https://onedrive.live.com/?authkey=x"));
    CHECK(!browserUrl("https://onedrive.live.com@example.invalid/"));
    CHECK(!browserUrl("https://tenant.sharepoint.com.evil.invalid/"));
    CHECK(!browserUrl("file:///tmp/file"));
    CHECK(icons("unrecognized").isEmpty());
    for (const auto &state : {"online", "cached", "pinned", "conflict", "pending", "interrupted"}) {
        CHECK(!icons(state).isEmpty());
        CHECK(label(state) != "Status unavailable");
    }
}

static void listings()
{
    // A nonnumeric device cannot coincide with a real FUSE device.
    const Mount mount{"1", "fixture-" + QString::number(getpid()), "/test"};
    const auto name = QString("onedrive-fuse.status.v1.%1.%2").arg(getuid()).arg(mount.device).toUtf8();
    const int server = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    sockaddr_un addr{};
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path + 1, name.constData(), name.size());
    CHECK(!bind(server, reinterpret_cast<sockaddr *>(&addr), offsetof(sockaddr_un, sun_path) + 1 + name.size()));
    CHECK(!listen(server, 4));
    constexpr int count = 10000;
    std::atomic<int> calls{0};
    std::thread fixture([&] {
        QJsonObject entries;
        for (int i = 0; i < count; ++i)
            entries.insert(QString::number(i), "online");
        for (int round = 0; round < 3; ++round) {
            const int fd = accept(server, nullptr, nullptr);
            CHECK(fd >= 0);
            ++calls;
            QByteArray request;
            char buf[256];
            while (auto n = read(fd, buf, sizeof(buf))) {
                CHECK(n > 0);
                request.append(buf, n);
            }
            CHECK(request == (round == 0 ? R"(["/",null,true])" : R"(["/",1,true])"));
            if (round == 2)
                entries.insert("17", "pinned");
            QJsonArray response{round == 2 ? 2 : 1, entries, QJsonObject{{"directory", "/"}}};
            if (round == 1)
                response = {1, QJsonValue::Null};
            const auto reply = QJsonDocument(response).toJson(QJsonDocument::Compact);
            CHECK(write(fd, reply.constData(), reply.size()) == reply.size());
            close(fd);
        }
        close(server);
    });
    Overlay overlay([&] { return Mounts{{mount.root, mount}}; });
    int added = 0, removed = 0, updated = 0;
    QObject::connect(&overlay, &KOverlayIconPlugin::overlaysChanged, [&](const QUrl &url, const QStringList &icons) {
        CHECK(overlay.getOverlays(url) == icons);
        if (icons.isEmpty())
            ++removed;
        else if (icons == OneDrive::icons("online"))
            ++added;
        else {
            CHECK(url.toLocalFile() == "/test/17" && icons == OneDrive::icons("pinned"));
            ++updated;
        }
    });
    for (int i = 0; i < count; ++i)
        CHECK(overlay.getOverlays(QUrl::fromLocalFile("/test/" + QString::number(i))).isEmpty());
    CHECK(calls == 0);
    until([&] { return added == count; });
    CHECK(calls == 1);
    until([&] { return updated == 1; });
    CHECK(calls == 3 && removed == 0 && added == count);
    fixture.join();
    until([&] { return removed == count; });
    CHECK(overlay.getOverlays(QUrl("file:///test/17")).isEmpty());
}

// Invoked only by the disposable --local mount fixture in test_mount.py.
static void mounted()
{
    const auto dir = QCoreApplication::applicationDirPath();
    const auto url = QUrl::fromLocalFile(QDir::current().absoluteFilePath("mnt/notes"));
    QPluginLoader loader(dir + "/onedrivefuseoverlay.so");
    auto overlay = qobject_cast<KOverlayIconPlugin *>(loader.instance());
    CHECK(overlay);
    const KPluginMetaData metadata(dir + "/onedrivefuseactions.so");
    auto plugin = KPluginFactory::instantiatePlugin<KAbstractFileItemActionPlugin>(metadata);
    CHECK(plugin);
    QWidget parent;
    const KFileItemListProperties props(KFileItemList{KFileItem(url, "text/plain", S_IFREG)});
    const auto run = [&](const QString &state, const QString &title, const QString &success) {
        until([&] { return overlay->getOverlays(url) == icons(state); });
        const auto actions = plugin.plugin->actions(props, &parent);
        CHECK(actions.size() == 1);
        auto menu = actions.first()->menu();
        CHECK(menu);
        until([&] { return menu->actions().first()->text().startsWith("Status: "); });
        CHECK(menu->actions().first()->text() == "Status: " + label(state));
        for (auto action : menu->actions()) {
            if (action->text() != title)
                continue;
            action->trigger();
            until([&] {
                for (auto window : QApplication::topLevelWidgets()) {
                    auto dialog = qobject_cast<QMessageBox *>(window);
                    if (dialog && dialog->isVisible()) {
                        CHECK(dialog->text().startsWith(success));
                        dialog->close();
                        return true;
                    }
                }
                return false;
            });
            return;
        }
        CHECK(false);
    };
    run("online", "Always keep on this device", "Pinned 1");
    run("pinned", "Unpin", "Removed 1");
    run("cached", "Free up space", "Freed ");
    until([&] { return overlay->getOverlays(url) == icons("online"); });
    delete plugin.plugin;
}

int main(int argc, char **argv)
{
    QApplication app(argc, argv);
    if (app.arguments().contains("--fixture")) {
        mounted();
        qInfo("Dolphin local mount tests passed");
        return 0;
    }
    plugins();
    selection();
    listings();
    qInfo("Dolphin plugin, selection and live listing tests passed");
}
