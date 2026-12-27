// SPDX-License-Identifier: MIT
#include "client.h"
#include <KAbstractFileItemActionPlugin>
#include <KFileItem>
#include <KFileItemListProperties>
#include <KPluginFactory>
#include <QApplication>
#include <QDesktopServices>
#include <QDialog>
#include <QDialogButtonBox>
#include <QJsonDocument>
#include <QLocale>
#include <QMenu>
#include <QMessageBox>
#include <QPointer>
#include <QPlainTextEdit>
#include <QProcess>
#include <QVBoxLayout>

using namespace OneDrive;

namespace {
void inform(const QString &message)
{
    auto box = new QMessageBox(QMessageBox::Information, "OneDrive", message, QMessageBox::Ok);
    box->setTextFormat(Qt::PlainText);
    box->setAttribute(Qt::WA_DeleteOnClose);
    box->show();
}

void showStatus(const QStringList &lines)
{
    auto dialog = new QDialog;
    dialog->setAttribute(Qt::WA_DeleteOnClose);
    dialog->setWindowTitle("OneDrive status");
    auto layout = new QVBoxLayout(dialog);
    auto text = new QPlainTextEdit(dialog);
    text->setReadOnly(true);
    text->setAccessibleName("File availability");
    text->setPlainText(lines.join('\n'));
    layout->addWidget(text);
    auto buttons = new QDialogButtonBox(QDialogButtonBox::Close, dialog);
    QObject::connect(buttons, &QDialogButtonBox::rejected, dialog, &QDialog::reject);
    layout->addWidget(buttons);
    dialog->resize(520, lines.size() == 1 ? 150 : 360);
    dialog->show();
    text->setFocus();
}

void review(const QString &device, const QJsonArray &paths)
{
    const auto input = QJsonDocument(QJsonArray{device, paths}).toJson(QJsonDocument::Compact);
    if (input.size() > 32768)
        return inform("Select fewer items and try again.");
    auto process = new QProcess(qApp);
    QObject::connect(process, &QProcess::errorOccurred, process, [process](QProcess::ProcessError e) {
        if (e == QProcess::FailedToStart) {
            inform("Could not start conflict review. Install onedrive-fuse-tray.");
            process->deleteLater();
        }
    });
    QObject::connect(process, &QProcess::finished, process, [process](int code, QProcess::ExitStatus exit) {
        if (code || exit != QProcess::NormalExit)
            inform("Could not complete conflict review. Check the mount and sync status.");
        process->deleteLater();
    });
    process->start("onedrive-fuse-tray", {"--review-selection"});
    process->write(input);
    process->closeWriteChannel();
}

void report(const QString &action, const QByteArray &data)
{
    const auto reply = QJsonDocument::fromJson(data).object();
    const auto done = reply.value("done").toInteger(-1);
    const auto skipped = reply.value("skipped").toInteger(-1);
    const auto bytes = reply.value("bytes").toInteger(-1);
    if (done < 0 || skipped < 0 || bytes < 0)
        return inform("Could not confirm the result. Check the mount and OneDrive status.");
    if (action == "view") {
        const auto link = reply.value("url").toString();
        if (!browserUrl(link) || !QDesktopServices::openUrl(QUrl(link, QUrl::StrictMode)))
            inform("Could not open an online link. Check the connection and sync status.");
        return;
    }
    QString text;
    if (action == "free")
        text = QString("Freed %1 from %2 file(s).").arg(QLocale().formattedDataSize(bytes)).arg(done);
    else if (action == "unpin")
        text = QString("Removed %1 pin(s). Parent pins still apply.").arg(done);
    else {
        text = QString("Pinned %1 item(s) for offline use.").arg(done);
        if (reply.value("running").toInt())
            text += "\nA download is already in progress.";
        if (reply.value("busy").toInt())
            text += "\nSome downloads could not start. Retry when the current download finishes.";
    }
    if (skipped)
        text += QString("\nSkipped or incomplete: %1. Check the sync queue and connectivity.").arg(skipped);
    inform(text);
}

void activate(const Selection &selection, const QString &action, const QJsonArray &paths,
              const QJsonValue &revision)
{
    if (QJsonDocument(QJsonArray{action, paths}).toJson(QJsonDocument::Compact).size() > 32768)
        return inform("Select fewer items and try again.");
    // Menus can outlive the original mount, pin, or journal state.
    if (!selection.valid(mounts()))
        return inform("Mount changed. Select the items again.");
    status(qApp, selection.mount, selection.directory, {}, [=](const Status &fresh) {
        // A replacement at the same path can turn a file operation into a
        // recursive one while leaving its badge unchanged.
        if (fresh.revision != revision || commands(selection, fresh).value(action) != paths ||
            !selection.valid(mounts()))
            return inform("Selection changed or unavailable. Select the items again.");
        if (action == "review")
            return review(selection.mount.device, paths);
        exchange(qApp, selection.mount, true, {action, paths},
                 [action](const auto &reply) { report(action, reply); });
    });
}

void populate(QMenu *menu, const Selection &selection, const Status &current)
{
    menu->clear();
    if (!current.mount || !selection.valid(mounts())) {
        menu->addAction("OneDrive status unavailable")->setEnabled(false);
        return;
    }
    QStringList lines;
    for (const auto &path : selection.paths) {
        const auto name = path.mid(selection.directory.size() + 1);
        lines.append(name + ": " + label(current.badges.value(name).toString()));
    }
    const auto caption = lines.size() == 1
        ? "Status: " + label(current.badges.value(selection.paths.first().mid(selection.directory.size() + 1)).toString())
        : QString("Show status for %1 items…").arg(lines.size());
    menu->addAction(caption, [lines] { showStatus(lines); });
    const auto available = commands(selection, current);
    const auto revision = current.revision;
    if (!available.isEmpty())
        menu->addSeparator();
    const auto add = [&](const QString &action, const QString &title) {
        const auto paths = available.value(action);
        if (!paths.isEmpty())
            menu->addAction(title, [=] { activate(selection, action, paths, revision); });
    };
    add("review", "Resolve conflicts…");
    add("pin", "Always keep on this device");
    add("unpin", "Unpin");
    add("free", "Free up space");
    add("view", "View online");
}
}

class OneDriveActions final : public KAbstractFileItemActionPlugin {
    Q_OBJECT
    QPointer<QMenu> previous;
public:
    explicit OneDriveActions(QObject *parent, const QVariantList &)
        : KAbstractFileItemActionPlugin(parent) {}

    QList<QAction *> actions(const KFileItemListProperties &info, QWidget *parent) override
    {
        // Dolphin reuses the factory instance and parent window for many menus.
        if (previous)
            previous->deleteLater();
        const auto items = info.items();
        if (items.isEmpty() || items.size() > 256 || !parent)
            return {};
        Selection selection;
        for (const auto &item : items) {
            const auto path = localPath(item.url());
            if (path.isEmpty())
                return {};
            selection.paths.append(path);
            if (item.isDir())
                selection.folders.insert(path);
        }
        const auto table = mounts();
        selection.directory = parentPath(selection.paths.first());
        selection.mount = locate(table, selection.directory);
        if (!selection.valid(table))
            return {};
        auto menu = new QMenu("OneDrive", parent);
        previous = menu;
        connect(this, &QObject::destroyed, menu, &QObject::deleteLater);
        menu->addAction("Checking OneDrive status…")->setEnabled(false);
        status(menu, selection.mount, selection.directory, {}, [menu, selection](const Status &current) {
            populate(menu, selection, current);
        });
        return {menu->menuAction()};
    }
};

K_PLUGIN_CLASS_WITH_JSON(OneDriveActions, "actions.json")
#include "actions.moc"
