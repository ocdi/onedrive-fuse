use super::*;
use gtk::{
    Align,
    Orientation::{Horizontal, Vertical},
};
use std::{cell::RefCell, rc::Rc};

pub struct StatusWindow {
    window: gtk::ApplicationWindow,
    selector: gtk::DropDown,
    profile_bar: gtk::Box,
    all: gtk::ToggleButton,
    profiles: Rc<RefCell<Vec<Profile>>>,
    heading: gtk::Label,
    totals: gtk::Label,
    cloud: gtk::Image,
}

fn caption(text: &str, class: &str) -> gtk::Label {
    let widget = label(text, class);
    widget.set_wrap(true);
    widget.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    widget.set_hexpand(true);
    widget
}

// Only build widgets for visible operations, even with a full journal.
type Resolve = Rc<dyn Fn(&gtk::Button, Option<(Option<String>, FileSelection)>)>;

fn list(model: &gio::ListStore, resolve: Option<Resolve>) -> gtk::ListView {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_bind(move |_, object| {
        let item = object.downcast_ref::<gtk::ListItem>().unwrap();
        let data = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let row = data.borrow::<Row>();
        let body = padded(Horizontal, 10, 12);
        body.set_margin_top(6);
        body.set_margin_bottom(6);
        let icon = if matches!(row.icon, PARTIAL | COMPLETE) {
            let svg = glib::Bytes::from_static(if row.icon == PARTIAL {
                include_bytes!("../../../nautilus/icons/pilvora-partial.svg")
            } else {
                include_bytes!("../../../nautilus/icons/pilvora-downloaded.svg")
            });
            gtk::Image::from_gicon(&gio::BytesIcon::new(&svg))
        } else {
            gtk::Image::from_icon_name(row.icon)
        };
        icon.set_pixel_size(17);
        if row.icon == "dialog-warning-symbolic" {
            icon.add_css_class("warning");
        }
        body.append(&icon);
        let column = gtk::Box::new(Vertical, 1);
        let title = caption(&row.title, "body");
        title.set_selectable(true);
        if matches!(row.icon, PARTIAL | COMPLETE) {
            title.set_wrap(false);
            title.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            title.set_tooltip_text(Some(&row.title));
        }
        column.append(&title);
        let detail = caption(&row.detail, "dim-label");
        if row.icon != "dialog-warning-symbolic" {
            detail.add_css_class("caption");
        }
        column.append(&detail);
        if let Some(fraction) = row.progress {
            let bar = gtk::ProgressBar::new();
            bar.set_fraction(fraction);
            bar.set_tooltip_text(Some(&format!("{:.0}%", fraction * 100.)));
            column.append(&bar);
        }
        body.append(&column);
        if row.size.is_some() || matches!(row.icon, PARTIAL | COMPLETE) {
            let (text, tip) = match (row.retrieved, row.size) {
                (Some(got), Some(size)) if got != size || row.icon == PARTIAL => (
                    format!("{} fetched\n{} total", bytes(got), bytes(size)),
                    format!("Retrieved: {got} bytes, including read-ahead and repeated ranges\nFile size: {size} bytes"),
                ),
                (_, Some(size)) => (bytes(size), format!("Total size: {size} bytes")),
                _ => ("—".into(), "Size unavailable".into()),
            };
            let value = label(&text, "caption");
            value.set_justify(gtk::Justification::Right);
            value.add_css_class("dim-label");
            value.set_tooltip_text(Some(&tip));
            body.append(&value);
        }
        if let Some(at) = row.at
            && let Ok(local) = glib::DateTime::from_unix_local(at)
            && let Ok(stamp) = local.format("%b %e\n%H:%M:%S")
        {
            let time = label(&stamp, "caption");
            time.add_css_class("dim-label");
            time.set_justify(gtk::Justification::Right);
            if let Ok(full) = local.format("%c %Z") {
                time.set_tooltip_text(Some(&full));
            }
            body.append(&time);
        }
        if let (Some(file), Some(resolve)) = (row.resolve.clone(), resolve.clone()) {
            let button = gtk::Button::with_label("Resolve…");
            button.set_valign(Align::Center);
            button.set_tooltip_text(Some(&format!("Review {}", row.title)));
            button.connect_clicked(move |button| resolve(button, Some(file.clone())));
            body.append(&button);
        }
        item.set_child(Some(&body));
    });
    let view = gtk::ListView::new(
        Some(gtk::NoSelection::new(Some(model.clone()))),
        Some(factory),
    );
    view.set_show_separators(true);
    view
}

fn rows(mut report: Report, completed_only: bool) -> Vec<Row> {
    let mut result = Vec::new();
    if !completed_only {
        for row in &mut report.attention {
            row.icon = "dialog-warning-symbolic";
        }
        result.append(&mut report.operations);
        result.append(&mut report.cancelled);
    } else {
        report.history.retain(|row| row.icon != PARTIAL);
    }
    if report.notices.is_empty()
        && report.history.is_empty()
        && result.is_empty()
        && (completed_only || report.attention.is_empty())
    {
        report.history.push(Row {
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            icon: "document-open-recent-symbolic",
            title: if report.history_unavailable {
                "History is not available for this profile yet."
            } else {
                "No completed transfers in the last 24 hours."
            }.into(),
            detail: if report.history_unavailable {
                "Start the profile with the updated Pilvora client to record new operations."
            } else {
                "New uploads, downloads and other synced changes will appear here. Partial downloads appear in All activity."
            }.into(),
            at: None,
        });
    }
    result.append(&mut report.history);
    // Stable order for same-second changes; retain the journal's completion order.
    result.sort_by_key(|row| std::cmp::Reverse(row.at));
    // Keep recovery actions reachable even after a burst of downloads.
    if !completed_only {
        result.splice(..0, report.attention);
    }
    if !completed_only && report.more {
        result.push(Row {
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            icon: "dialog-information-symbolic",
            title: "Showing the first 500 pending items".into(),
            at: None,
            detail: "Run pilvora status for the full list.".into(),
        });
    }
    for title in report.notices {
        result.push(Row {
            title,
            detail: String::new(),
            icon: "dialog-information-symbolic",
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            at: None,
        });
    }
    result
}

fn replace(view: &gtk::ListView, model: &gio::ListStore, previous: &mut Vec<Row>, next: Vec<Row>) {
    let same = previous
        .iter()
        .zip(&next)
        .take_while(|(a, b)| a == b)
        .count();
    let tail = previous[same..]
        .iter()
        .rev()
        .zip(next[same..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if same + tail == previous.len() && previous.len() == next.len() {
        return;
    }
    let additions: Vec<_> = next[same..next.len() - tail]
        .iter()
        .cloned()
        .map(glib::BoxedAnyObject::new)
        .collect();
    // GTK can keep the old first item anchored when rows are prepended.
    // Check before the splice so browsing older activity stays uninterrupted.
    let follow = same == 0
        && !previous.is_empty()
        && !next.is_empty()
        && view.vadjustment().is_some_and(|a| a.value() <= a.lower());
    model.splice(
        same as u32,
        (previous.len() - same - tail) as u32,
        &additions,
    );
    if follow {
        // GTK 4.8 predates ListView::scroll_to.
        let _ = view.activate_action("list.scroll-to-item", Some(&0u32.to_variant()));
    }
    *previous = next;
}

type Journal = (Option<String>, std::path::PathBuf);

fn read_selection(journals: &[Journal]) -> Result<Report> {
    let mut combined = Report::default();
    for (name, dir) in journals {
        let label = name.as_deref().unwrap_or("Default");
        let mut report = match read(dir) {
            Ok(report) => report,
            Err(_) if journals.len() > 1 => {
                combined
                    .notices
                    .push(format!("{label} · Sync details unavailable. Retrying…"));
                continue;
            }
            Err(error) => return Err(error),
        };
        for row in &mut report.conflicts {
            if let Some((owner, _)) = &mut row.resolve {
                owner.clone_from(name);
            }
        }
        if journals.len() == 1 {
            return Ok(report);
        }
        for (dest, rows) in [
            (&mut combined.conflicts, report.conflicts),
            (&mut combined.operations, report.operations),
            (&mut combined.attention, report.attention),
            (&mut combined.cancelled, report.cancelled),
            (&mut combined.history, report.history),
        ] {
            dest.extend(rows.into_iter().map(|mut row| {
                row.detail = format!("{label} · {}", row.detail);
                row
            }));
        }
        if report.history_unavailable {
            combined
                .notices
                .push(format!("{label} · History unavailable"));
        }
        combined.more_conflicts |= report.more_conflicts;
        if report.more {
            combined.notices.push(format!("{label} · Showing the first 500 pending items. Run pilvora status for the full list."));
        }
    }
    combined
        .conflicts
        .sort_by_key(|row| (row.resolve.is_none(), std::cmp::Reverse(row.at)));
    Ok(combined)
}

impl StatusWindow {
    pub fn new(app: &gtk::Application, events: &Sender) -> Self {
        let window = gtk::ApplicationWindow::builder()
            .application(app)
            .title("Pilvora · Sync status")
            .default_width(480)
            .default_height(520)
            .build();
        let header = gtk::HeaderBar::new();
        window.set_titlebar(Some(&header));
        let selector = gtk::DropDown::from_strings(&[]);
        selector.set_tooltip_text(Some("Switch profile"));
        header.set_title_widget(Some(&label("Sync status", "heading")));
        let body = gtk::Box::new(Vertical, 0);
        window.set_child(Some(&body));
        let profile = padded(Horizontal, 12, 14);
        profile.set_margin_bottom(0);
        profile.append(&label("Profile", "dim-label"));
        selector.set_hexpand(true);
        profile.append(&selector);
        body.append(&profile);
        let top = padded(Horizontal, 16, 18);
        let cloud = gtk::Image::new();
        cloud.set_pixel_size(46);
        top.append(&cloud);
        let summary = gtk::Box::new(Vertical, 4);
        let heading = caption("Checking sync status…", "title-2");
        let totals = caption("", "dim-label");
        summary.append(&heading);
        summary.append(&totals);
        top.append(&summary);
        body.append(&top);
        let filters = gtk::Box::new(Horizontal, 0);
        filters.set_homogeneous(true);
        filters.add_css_class("linked");
        filters.set_margin_start(14);
        filters.set_margin_end(14);
        filters.set_margin_bottom(12);
        let all = gtk::ToggleButton::with_label("All activity");
        let completed = gtk::ToggleButton::with_label("Completed");
        completed.set_group(Some(&all));
        all.set_active(true);
        filters.append(&all);
        filters.append(&completed);
        body.append(&filters);
        let profiles = Rc::new(RefCell::new(Vec::<Profile>::new()));
        let items = profiles.clone();
        let choice = selector.downgrade();
        let tx = events.clone();
        let resolve: Resolve = Rc::new(move |button, file| {
            if let Some(choice) = choice.upgrade()
                && let Some(parent) = button.root().and_downcast::<gtk::ApplicationWindow>()
            {
                let items = items.borrow();
                let (profile, file) = match file {
                    Some((name, file)) => (items.iter().find(|p| p.name == name), Some(file)),
                    None => (items.get(choice.selected() as usize), None),
                };
                if let Some(profile) = profile {
                    crate::conflicts::open(&parent, profile, tx.clone(), file);
                }
            }
        });
        let conflicts = gtk::Box::new(Vertical, 0);
        conflicts.set_visible(false);
        let bar = padded(Horizontal, 8, 12);
        bar.set_margin_top(0);
        bar.set_margin_bottom(4);
        let count = label("Conflicts", "heading");
        count.set_hexpand(true);
        bar.append(&count);
        let review = gtk::Button::with_label("Review all…");
        let review_all = resolve.clone();
        review.connect_clicked(move |button| review_all(button, None));
        bar.append(&review);
        conflicts.append(&bar);
        let pinned = gio::ListStore::new::<glib::BoxedAnyObject>();
        let conflict_list = list(&pinned, Some(resolve));
        let conflict_scroll = gtk::ScrolledWindow::builder()
            .child(&conflict_list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(150)
            .build();
        conflicts.append(&conflict_scroll);
        body.append(&conflicts);
        let model = gio::ListStore::new::<glib::BoxedAnyObject>();
        let activity_list = list(&model, None);
        let scroll = gtk::ScrolledWindow::builder()
            .child(&activity_list)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        let empty = label("Reading operations…", "dim-label");
        empty.set_xalign(0.5);
        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.add_child(&empty);
        stack.add_child(&scroll);
        body.append(&gtk::Separator::new(Horizontal));
        body.append(&stack);
        body.append(&gtk::Separator::new(Horizontal));
        let footer = padded(Horizontal, 8, 14);
        let activity = gtk::Button::with_label("Manage profiles");
        let tx = events.clone();
        activity.connect_clicked(move |_| {
            let _ = tx.try_send(Event::Action(Action::Show));
        });
        footer.append(&activity);
        body.append(&footer);
        let view = Self {
            window,
            selector,
            profile_bar: profile,
            all: all.clone(),
            profiles,
            heading,
            totals,
            cloud,
        };
        let items = view.profiles.clone();
        let choice = view.selector.clone();
        let window = view.window.clone();
        let clear = model.clone();
        let message = empty.clone();
        let pages = stack.clone();
        let section = conflicts.clone();
        let clear_conflicts = pinned.clone();
        let profiles = view.profiles.clone();
        let summary = (
            view.cloud.clone(),
            view.heading.clone(),
            view.totals.clone(),
        );
        let (wake, changes) = async_channel::bounded(1);
        let reload = wake.clone();
        let position = scroll.vadjustment();
        completed.connect_toggled(move |_| {
            position.set_value(0.);
            let _ = reload.try_send(());
        });
        let filter = completed.clone();
        view.selector.connect_selected_notify(move |choice| {
            clear.remove_all();
            filter.set_label("Completed");
            all.set_active(true);
            message.set_text("Reading operations…");
            pages.set_visible_child(&message);
            section.set_visible(false);
            clear_conflicts.remove_all();
            let _ = wake.try_send(());
            Self::show_selection(
                &profiles.borrow(),
                choice.selected() as usize,
                &summary.0,
                &summary.1,
                &summary.2,
            );
        });
        // Keep a single in-flight read. Discard its result if the user
        // switched accounts or closed the window while SQLite was busy.
        glib::spawn_future_local(async move {
            let selected = || {
                let profiles = items.borrow();
                let index = choice.selected() as usize;
                let selected = if index == profiles.len() && index > 1 {
                    profiles.as_slice()
                } else {
                    std::slice::from_ref(profiles.get(index)?)
                };
                selected
                    .iter()
                    .map(|p| Some((p.name.clone(), p.state.clone()?)))
                    .collect::<Option<Vec<Journal>>>()
            };
            let mut previous = Vec::new();
            let mut previous_conflicts = Vec::new();
            while window.is_visible() {
                let started = std::time::Instant::now();
                let _ = changes.try_recv();
                let Some(dir) = selected() else {
                    model.remove_all();
                    pinned.remove_all();
                    conflicts.set_visible(false);
                    empty.set_text("Sync details unavailable. Retrying…");
                    stack.set_visible_child(&empty);
                    let _ = glib::future_with_timeout(Duration::from_secs(1), changes.recv()).await;
                    continue;
                };
                let path = dir.clone();
                let result = gio::spawn_blocking(move || read_selection(&path))
                    .await
                    .ok()
                    .and_then(Result::ok);
                if !window.is_visible() {
                    break;
                }
                if selected().as_ref() != Some(&dir) {
                    continue;
                }
                if model.n_items() == 0 {
                    previous.clear();
                }
                let next = match result {
                    Some(mut report) => {
                        completed.set_label(&format!(
                            "Completed ({})",
                            report
                                .history
                                .iter()
                                .filter(|row| row.icon != PARTIAL)
                                .count()
                        ));
                        let mut files = std::mem::take(&mut report.conflicts);
                        for row in &mut files {
                            row.icon = "dialog-warning-symbolic";
                        }
                        let available = files.iter().filter(|r| r.resolve.is_some()).count();
                        review.set_visible(
                            dir.len() == 1
                                && (available > 1 || (report.review && report.more_conflicts)),
                        );
                        let suffix = if report.more_conflicts { "+" } else { "" };
                        count.set_text(&format!("Conflicts ({}{suffix})", files.len()));
                        conflicts.set_visible(!completed.is_active() && !files.is_empty());
                        if pinned.n_items() == 0 {
                            previous_conflicts.clear();
                        }
                        replace(&conflict_list, &pinned, &mut previous_conflicts, files);
                        rows(report, completed.is_active())
                    }
                    None => {
                        empty.set_text("Sync details unavailable. Retrying…");
                        completed.set_label("Completed");
                        conflicts.set_visible(false);
                        pinned.remove_all();
                        Vec::new()
                    }
                };
                replace(&activity_list, &model, &mut previous, next);
                if model.n_items() == 0 {
                    stack.set_visible_child(&empty);
                } else {
                    stack.set_visible_child(&scroll);
                }
                let delay = Duration::from_secs(1)
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_millis(100));
                let _ = glib::future_with_timeout(delay, changes.recv()).await;
            }
            model.remove_all();
            pinned.remove_all();
        });
        view
    }

    pub fn visible(&self) -> bool {
        self.window.is_visible()
    }

    fn show_selection(
        profiles: &[Profile],
        index: usize,
        cloud: &gtk::Image,
        heading: &gtk::Label,
        totals: &gtk::Label,
    ) {
        let combined = index == profiles.len() && index > 1;
        let Some(p) = (if combined {
            profiles.iter().max_by_key(|p| p.status())
        } else {
            profiles.get(index)
        }) else {
            return;
        };
        if combined {
            heading.set_text("All profiles");
            use crate::profiles::Status;
            let mut counts = Vec::new();
            for (status, label) in [
                (Status::Error, "with issues"),
                (Status::Waiting, "waiting"),
                (Status::Busy, "busy"),
                (Status::Idle, "idle"),
                (Status::Stopped, "stopped"),
            ] {
                let count = profiles.iter().filter(|p| p.status() == status).count();
                if count > 0 {
                    counts.push(format!("{count} {label}"));
                }
            }
            totals.set_text(&counts.join(" · "));
        } else if p.state.is_none() {
            cloud.set_icon_name(Some("dialog-warning-symbolic"));
            heading.set_text("Sync status unavailable");
            totals.set_text("Retrying…");
            return;
        }
        let image = crate::icon::cloud(p.status(), 92);
        cloud.set_paintable(Some(&gtk::gdk::MemoryTexture::new(
            image.width,
            image.height,
            gtk::gdk::MemoryFormat::A8r8g8b8,
            &glib::Bytes::from_owned(image.data),
            (image.width * 4) as usize,
        )));
        if !combined {
            heading.set_text(&p.description());
            totals.set_text(&crate::window::transfer_totals(p));
        }
    }

    pub fn update(&self, state: &Snapshot) {
        let mut next: Vec<_> = state
            .profiles
            .iter()
            .filter(|p| p.state.is_some())
            .cloned()
            .collect();
        // A failed monitor pass must never switch to another account.
        if let Some(old) = self
            .profiles
            .borrow()
            .get(self.selector.selected() as usize)
            && !next.iter().any(|p| p.name == old.name)
        {
            next.push(Profile {
                name: old.name.clone(),
                ..Default::default()
            });
        }
        if next.is_empty() {
            self.window.close();
            return;
        }
        let old = self.profiles.replace(next);
        let profiles = self.profiles.borrow();
        if !old
            .iter()
            .map(|p| (&p.name, &p.state))
            .eq(profiles.iter().map(|p| (&p.name, &p.state)))
        {
            let selected = old
                .get(self.selector.selected() as usize)
                .and_then(|old| profiles.iter().position(|p| p.name == old.name))
                .unwrap_or(if profiles.len() > 1 {
                    profiles.len()
                } else {
                    0
                });
            let mut names: Vec<_> = profiles.iter().map(Profile::label).collect();
            self.profile_bar.set_visible(profiles.len() > 1);
            if profiles.len() > 1 {
                names.push("All profiles");
            }
            self.selector.set_selected(gtk::INVALID_LIST_POSITION);
            self.selector.set_model(Some(&gtk::StringList::new(&names)));
            self.selector.set_selected(selected as u32);
        }
        Self::show_selection(
            &profiles,
            self.selector.selected() as usize,
            &self.cloud,
            &self.heading,
            &self.totals,
        );
    }

    pub fn present(&self, state: &Snapshot, target: Option<Option<String>>) {
        self.update(state);
        if let Some(name) = target
            && let Some(index) = self.profiles.borrow().iter().position(|p| p.name == name)
        {
            self.selector.set_selected(index as u32);
            self.all.set_active(true);
        }
        self.window.present();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combined_conflicts_keep_their_owner_when_a_journal_fails() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut journals = Vec::new();
        for name in ["home", "work", "unavailable"] {
            let dir = tmp.path().join(name);
            if name != "unavailable" {
                std::fs::create_dir(&dir)?;
                Connection::open(dir.join("index.sqlite"))?.execute_batch(
                    "CREATE TABLE files(path,state); INSERT INTO files VALUES('/same','conflict');",
                )?;
            }
            journals.push((Some(name.to_owned()), dir));
        }
        let report = read_selection(&journals)?;
        assert_eq!(report.conflicts.len(), 2);
        for (row, (name, _)) in report.conflicts.iter().zip(journals) {
            let (owner, file) = row.resolve.as_ref().unwrap();
            assert_eq!(owner, &name);
            assert_eq!(file.path, "/same");
        }
        assert!(
            report
                .notices
                .iter()
                .any(|n| n.starts_with("unavailable · Sync details"))
        );
        Ok(())
    }

    #[test]
    fn completed_filter_shows_history_even_with_a_full_queue() {
        let row = |title: &str| Row {
            resolve: None,
            retrieved: None,
            size: None,
            progress: None,
            icon: "go-up-symbolic",
            title: title.into(),
            detail: String::new(),
            at: Some(123),
        };
        let report = Report {
            operations: vec![row("queued"); 500],
            more: true,
            history: vec![
                Row {
                    icon: PARTIAL,
                    ..row("preview")
                },
                row("done"),
            ],
            ..Default::default()
        };
        let filtered = rows(report, true);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].title, "done");
        assert!(rows(Report::default(), true)[0].title.contains("24 hours"));
    }

    #[test]
    fn live_rows_replace_pending_uploads_and_sort_with_history() {
        let mut report = Report::default();
        let pending = Row {
            resolve: None,
            retrieved: None,
            size: None,
            icon: "go-up-symbolic",
            title: "/a".into(),
            detail: "queued".into(),
            at: Some(1),
            progress: None,
        };
        report.operations.push(pending.clone());
        report.history.push(Row {
            title: "/previous".into(),
            at: Some(3),
            ..pending
        });
        let transfer = |path: &str, at, upload, partial, total| Transfer {
            full_download_ms: None,
            download_id: None,
            cancelling: false,
            path: path.into(),
            at,
            upload,
            partial,
            done: total / 2,
            total,
        };
        report.merge(vec![
            transfer("/a", 2, true, false, 100),
            transfer("/movie", 4, false, false, 8 << 20),
            transfer("/seek", 5, false, true, 8 << 20),
        ]);
        let list = rows(report, false);
        assert_eq!(
            list.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(),
            ["/seek", "/movie", "/previous", "/a"]
        );
        assert_eq!(list[0].progress, None);
        assert_eq!(list[1].progress, Some(0.5));
        assert!(list[3].detail.starts_with("Uploading"));
        assert_eq!(list[3].progress, None);
    }

    fn contains(widget: &gtk::Widget, text: &str) -> bool {
        if widget
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label.text().contains(text))
        {
            return true;
        }
        let mut child = widget.first_child();
        while let Some(w) = child {
            if contains(&w, text) {
                return true;
            }
            child = w.next_sibling();
        }
        false
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn resolve_row_reviews_only_the_selected_file() {
        use crate::conflict_protocol::{Choice, Conflict, Reply, Request};
        use std::{
            io::{Read, Write},
            os::unix::{fs::PermissionsExt, net::UnixListener},
        };
        let tmp = tempfile::tempdir().unwrap();
        std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let db = Connection::open(tmp.path().join("index.sqlite")).unwrap();
        db.execute_batch("CREATE TABLE mount_scope(path); INSERT INTO mount_scope VALUES('/scope');
            CREATE TABLE files(path,state);
            INSERT INTO files VALUES('/scope/a','conflict'),('/scope/b','conflict'),('/scope/c','queued');").unwrap();
        let listener = UnixListener::bind(tmp.path().join("conflicts.sock")).unwrap();
        let server = std::thread::spawn(move || {
            for apply in [false, true] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).unwrap();
                let request = serde_json::from_slice::<Request>(&bytes).unwrap();
                let reply = if apply {
                    assert!(
                        matches!(request, Request::Apply { tickets, choice: Choice::KeepBoth } if tickets == ["b"])
                    );
                    Reply::Applied {
                        queued: 1,
                        skipped: 0,
                    }
                } else {
                    assert!(matches!(request, Request::ReviewSelection(paths) if paths == ["/b"]));
                    // Selection can also return a move whose source matches.
                    let files = ["other", "b"]
                        .into_iter()
                        .map(|id| Conflict {
                            ticket: id.into(),
                            path: format!("/{id}"),
                            source: (id == "other").then(|| "/b".into()),
                            size: 1,
                            alternative: format!("/{id} (2)"),
                            overwrite_size: None,
                            local_modified: None,
                            online_modified: None,
                            can_overwrite_local: false,
                        })
                        .collect();
                    Reply::Review { files, manual: 0 }
                };
                stream
                    .write_all(&serde_json::to_vec(&reply).unwrap())
                    .unwrap();
            }
        });
        let app = gtk::Application::builder()
            .application_id("io.github.ocdi.ResolveRowTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE).unwrap();
        let view = StatusWindow::new(&app, &async_channel::unbounded().0);
        let mut state = Snapshot::default();
        state.profiles.push(Profile {
            state: Some(tmp.path().to_owned()),
            conflicts: 2,
            ..Default::default()
        });
        view.present(&state, None);
        assert!(!view.profile_bar.is_visible());
        fn find(widget: &gtk::Widget) -> Option<gtk::Button> {
            if widget.tooltip_text().as_deref() == Some("Review /b") {
                return widget.clone().downcast().ok();
            }
            let mut child = widget.first_child();
            while let Some(w) = child {
                if let Some(button) = find(&w) {
                    return Some(button);
                }
                child = w.next_sibling();
            }
            None
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "missing Resolve button"
            );
            if let Some(button) =
                find(view.window.upcast_ref()).filter(|b| b.is_mapped() && b.height() > 0)
            {
                assert!(contains(view.window.upcast_ref(), "Conflicts (2)"));
                assert!(contains(view.window.upcast_ref(), "Review all"));
                button.emit_clicked();
                break;
            }
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "missing single-file review"
            );
            if let Some(dialog) = gtk::Window::list_toplevels()
                .into_iter()
                .filter_map(|w| w.downcast::<gtk::Dialog>().ok())
                .find(|d| d.is_visible() && contains(d.upcast_ref(), "Conflict 1 of 1"))
            {
                assert!(contains(dialog.upcast_ref(), "/b (2)"));
                dialog.response(gtk::ResponseType::Accept);
                break;
            }
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        while !server.is_finished() {
            assert!(std::time::Instant::now() < deadline);
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        server.join().unwrap();
        db.execute("UPDATE files SET state='queued' WHERE path='/scope/b'", [])
            .unwrap();
        while find(view.window.upcast_ref()).is_some() {
            assert!(
                std::time::Instant::now() < deadline,
                "resolved row still shown"
            );
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        assert!(contains(view.window.upcast_ref(), "Conflicts (1)"));
        view.window.close();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn history_follows_new_rows_only_at_the_top() {
        let model = gio::ListStore::new::<glib::BoxedAnyObject>();
        let view = list(&model, None);
        let scroll = gtk::ScrolledWindow::builder().child(&view).build();
        let window = gtk::Window::builder()
            .default_width(480)
            .default_height(250)
            .child(&scroll)
            .build();
        let position = scroll.vadjustment();
        let mut previous = Vec::new();
        let mut refresh = |count: usize| {
            let next = (0..count)
                .rev()
                .take(100)
                .map(|i| Row {
                    resolve: None,
                    title: format!("/file-{i}"),
                    icon: COMPLETE,
                    detail: "Downloaded".into(),
                    size: Some(512),
                    retrieved: Some(512),
                    at: Some(i as i64),
                    progress: None,
                })
                .collect();
            replace(&view, &model, &mut previous, next);
        };
        refresh(40);
        window.present();
        let settle = || glib::timeout_future(Duration::from_millis(150));
        settle().await;
        assert!(position.upper() > position.page_size());
        refresh(44);
        settle().await;
        assert_eq!(position.value(), 0.);
        position.set_value(450.);
        settle().await;
        refresh(46);
        settle().await;
        assert!(position.value() >= 450.);
        position.set_value(0.);
        settle().await;
        refresh(110);
        settle().await;
        assert_eq!(position.value(), 0.);
        refresh(111);
        settle().await;
        assert_eq!(position.value(), 0.);
        window.close();
    }

    #[gtk::test]
    #[ignore = "needs a GTK display"]
    async fn sync_status_switches_profiles_and_clears_old_names() {
        let app = gtk::Application::builder()
            .application_id("io.github.ocdi.SyncStatusTest")
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(None::<&gio::Cancellable>).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let mut state = Snapshot::default();
        for (name, conflicts) in [("home", 0), ("work", 1)] {
            let dir = tmp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let db = Connection::open(dir.join("index.sqlite")).unwrap();
            db.execute_batch("CREATE TABLE files(path,state);").unwrap();
            if conflicts > 0 {
                db.execute_batch(
                    "INSERT INTO files VALUES('/project/draft','conflict');
                    CREATE TABLE upload_parent_conflicts(path PRIMARY KEY);
                    INSERT INTO upload_parent_conflicts VALUES('/project/draft');",
                )
                .unwrap();
            } else {
                db.execute_batch("INSERT INTO files VALUES('/notes','queued');")
                    .unwrap();
            }
            state.profiles.push(Profile {
                name: Some(name.into()),
                state: Some(dir),
                conflicts,
                ..Default::default()
            });
        }
        let view = StatusWindow::new(&app, &async_channel::unbounded().0);
        view.present(&state, None);
        assert!(view.profile_bar.is_visible());
        assert_eq!(view.selector.selected(), 2);
        let start = std::time::Instant::now();
        while !contains(view.window.upcast_ref(), "home · Upload")
            || !contains(view.window.upcast_ref(), "work · The original")
        {
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        for (name, expected, absent) in [
            ("work", "missing or replaced", "/notes"),
            ("home", "/notes", "/project/draft"),
        ] {
            view.present(&state, Some(Some(name.into())));
            let start = std::time::Instant::now();
            while !contains(view.window.upcast_ref(), expected) {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "missing {expected}"
                );
                glib::timeout_future(Duration::from_millis(20)).await;
            }
            assert!(!contains(view.window.upcast_ref(), absent));
        }
        let mut unavailable = state.clone();
        unavailable.profiles[0].state = None;
        view.update(&unavailable);
        assert_eq!(view.heading.text(), "Sync status unavailable");
        assert!(!contains(view.window.upcast_ref(), "/notes"));
        assert_eq!(
            view.profiles.borrow()[view.selector.selected() as usize]
                .name
                .as_deref(),
            Some("home")
        );
        view.update(&state);
        let listener =
            std::os::unix::net::UnixListener::bind(tmp.path().join("home/transfers.sock")).unwrap();
        let sender = std::thread::spawn(move || {
            use std::io::Write;
            let (mut socket, _) = listener.accept().unwrap();
            socket.write_all(br#"[{"path":"/movie","upload":false,"at":123,"done":2097152,"total":8388608,"partial":false}]"#).unwrap();
        });
        fn progress(widget: &gtk::Widget) -> Option<f64> {
            if let Some(bar) = widget.downcast_ref::<gtk::ProgressBar>() {
                return Some(bar.fraction());
            }
            let mut child = widget.first_child();
            while let Some(w) = child {
                if let Some(fraction) = progress(&w) {
                    return Some(fraction);
                }
                child = w.next_sibling();
            }
            None
        }
        let start = std::time::Instant::now();
        while progress(view.window.upcast_ref()) != Some(0.25) {
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        sender.join().unwrap();
        assert!(contains(view.window.upcast_ref(), "Downloading"));
        let db = Connection::open(tmp.path().join("home/index.sqlite")).unwrap();
        db.execute_batch(
            "BEGIN;
             DELETE FROM files;
             CREATE TABLE sync_history(id INTEGER PRIMARY KEY,operation,path,source,at,size,retrieved,read_bytes);
             INSERT INTO sync_history VALUES(1,'upload','/notes',NULL,unixepoch(),512,NULL,NULL);
             INSERT INTO sync_history VALUES(2,'partial','/movie',NULL,unixepoch(),8388608,16384,512);
             COMMIT;",
        )
        .unwrap();
        let start = std::time::Instant::now();
        while !contains(view.window.upcast_ref(), "Uploaded") {
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        assert!(contains(view.window.upcast_ref(), "Completed (1)"));
        assert!(contains(view.window.upcast_ref(), "Partial read · 512 B"));
        assert!(contains(
            view.window.upcast_ref(),
            "16.0 KiB fetched\n8.0 MiB total"
        ));
        db.execute(
            "UPDATE sync_history SET operation='download',at=unixepoch(),retrieved=size,read_bytes=size WHERE id=2",
            [],
        )
        .unwrap();
        let start = std::time::Instant::now();
        while !contains(view.window.upcast_ref(), "Completed (2)") {
            assert!(start.elapsed() < Duration::from_secs(5));
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        assert!(!contains(view.window.upcast_ref(), "Partial read · 512 B"));
        assert!(contains(view.window.upcast_ref(), "8.0 MiB"));
        assert!(contains(view.window.upcast_ref(), "Downloaded"));
        assert_eq!(progress(view.window.upcast_ref()), None);
        assert!(!contains(view.window.upcast_ref(), "Upload · queued"));
        view.window.close();
    }
}
