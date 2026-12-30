mod auth;
#[path = "../../src/auth_status.rs"]
mod auth_status;
mod commands;
#[path = "../../src/conflict_protocol.rs"]
mod conflict_protocol;
mod conflicts;
#[path = "../../src/delete_status.rs"]
mod delete_status;
mod icon;
#[path = "../../src/online.rs"]
mod online;
mod preferences;
mod profiles;
mod queue;
#[path = "../../src/setup_protocol.rs"]
mod setup_protocol;
mod share;
#[path = "../../src/shared_edits.rs"]
mod shared_edits;
#[path = "../../src/sharing.rs"]
mod sharing;
mod stopping;
mod storage;
mod tray;
mod video_rules;
mod window;
mod wizard;

use gtk::prelude::*;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Show,
    Refresh,
    SyncStatus,
    ProfileStatus(Option<String>),
    Open(PathBuf),
    OpenAfterSetup {
        path: PathBuf,
        state: PathBuf,
        startup: bool,
    },
    ViewOnline(Option<String>),
    Add,
    Preferences,
    Defaults,
    Setup(Option<String>),
    Mount(Option<String>),
    Unmount(PathBuf),
    UnmountForRemount {
        path: PathBuf,
        state: PathBuf,
        expected: (u64, i32),
    },
    Service(Option<String>, &'static str),
    ShowProcesses(Option<String>),
    Quit,
}

enum Event {
    Action(Action),
    Update(profiles::Snapshot),
    WindowShown,
    TrayAvailable(bool),
    ServiceFinished(Option<String>),
    StartFailed(Option<String>, std::time::Instant, String),
    QuitForUpdate,
    Error(String),
}

type Sender = async_channel::Sender<Event>;

fn main() -> gtk::glib::ExitCode {
    const USAGE: &str =
        "Usage: onedrive-fuse-tray [--show]\n  --show    Open Manage profiles on launch";
    let mut args = std::env::args().skip(1);
    let show = match (args.next().as_deref(), args.next()) {
        (None, _) => false,
        (Some("--share-selection"), None) => {
            return if share::selection().is_ok() {
                gtk::glib::ExitCode::SUCCESS
            } else {
                gtk::glib::ExitCode::FAILURE
            };
        }
        (Some("--review-selection"), None) => {
            return match conflicts::selection() {
                Ok(()) => gtk::glib::ExitCode::SUCCESS,
                Err(_) => gtk::glib::ExitCode::FAILURE,
            };
        }
        (Some("--show"), None) => true,
        (Some("--help" | "-h"), None) => {
            println!("{USAGE}");
            return gtk::glib::ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return gtk::glib::ExitCode::FAILURE;
        }
    };
    gtk::glib::set_application_name("OneDrive");
    let app = gtk::Application::builder()
        .application_id("io.github.ocdi.OneDriveFuse")
        .build();
    app.connect_activate(move |app| {
        if let Some(window) = app.windows().first() {
            window.present();
            return;
        }
        window::run(app, show);
    });
    app.run_with_args(&["onedrive-fuse-tray"])
}
