// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vcview.py を Rust へ移植したもの

#![allow(deprecated)]

use std::cell::{Cell, RefCell};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gio, glib, pango};

use crate::commit;
use crate::config::RESOURCE_BASE;
use crate::dialogs;
use crate::doc::{self, Base, DiffOptions, Doc, Event, Meta, Visibility};
use crate::files;
use crate::recent::RecentType;
use crate::settings::{save_filters, settings};
use crate::tree::{self, FileState, Row, Tree};
use crate::vc::{self, Action, Conflict, Entry, Task, Vc};
use crate::widgets::file_button::FileButton;
use crate::widgets::path_label::PathLabel;
use crate::widgets::tree_view::MeldTreeView;

/// 設定 vc-status-filters の値と操作名
const STATUS_FILTERS: [(&str, &str); 5] = [
    ("flatten", "vc-flatten"),
    ("modified", "vc-status-modified"),
    ("normal", "vc-status-normal"),
    ("unknown", "vc-status-unknown"),
    ("ignored", "vc-status-ignored"),
];

/// 実行したコマンドとその出力を表示する
#[derive(Clone)]
struct Console {
    view: gtk::TextView,
    end: gtk::TextMark,
}

impl Console {
    fn new(view: gtk::TextView) -> Self {
        let buffer = view.buffer();
        for (name, color, weight) in [("command", None, 700), ("error", Some("#cc0000"), 400)] {
            let tag = gtk::TextTag::builder().name(name).weight(weight).build();
            tag.set_foreground(color);
            buffer.tag_table().add(&tag);
        }
        let end = buffer.create_mark(None, &buffer.end_iter(), false);
        Self { view, end }
    }

    fn write(&self, text: &str, tag: Option<&str>) {
        let buffer = self.view.buffer();
        let tags: Vec<&str> = tag.into_iter().collect();
        buffer.insert_with_tags_by_name(&mut buffer.end_iter(), text, &tags);
        self.view.scroll_mark_onscreen(&self.end);
    }
}

/// 処理を中止した場合に、実行中のコマンドを終了させる
struct Running {
    process: gio::Subprocess,
    name: String,
    console: Console,
}

impl Drop for Running {
    fn drop(&mut self) {
        if self.process.identifier().is_none() {
            return;
        }
        let (process, console) = (self.process.clone(), self.console.clone());
        console.write(&format!("killing '{}'\n", self.name), Some("error"));
        const SIGTERM: i32 = 15;
        process.send_signal(SIGTERM);
        glib::spawn_future_local(async move {
            if process.wait_future().await.is_ok() {
                let text = format!("killed (status was '{}')\n", exit_status(&process));
                console.write(&text, Some("error"));
            }
        });
    }
}

/// シグナルで終了した場合は負の値とする
fn exit_status(process: &gio::Subprocess) -> i32 {
    if process.has_exited() {
        process.exit_status()
    } else {
        -process.term_sig()
    }
}

pub struct VcView {
    this: Weak<Self>,
    base: Base,
    root: gtk::Box,
    tree: Tree,
    view: MeldTreeView,
    label: PathLabel,
    open_button: FileButton,
    selector: gtk::ComboBox,
    candidates: RefCell<Vec<Option<Rc<Vc>>>>,
    vc: RefCell<Option<Rc<Vc>>>,
    console: Console,
    console_box: gtk::Box,
    current: RefCell<Option<gtk::TreePath>>,
    previous_change: RefCell<Option<gtk::TreePath>>,
    next_change: RefCell<Option<gtk::TreePath>>,
    /// 候補の一覧を作成している間は、選択の変更を無視する
    populating: Cell<bool>,
}

impl Doc for VcView {
    fn base(&self) -> &Base {
        &self.base
    }

    fn root(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn visibility(&self) -> Visibility {
        Visibility {
            vc: true,
            ..Visibility::default()
        }
    }

    fn comparison(&self) -> Option<(RecentType, Vec<gio::File>)> {
        let vc = self.vc.borrow();
        let location = gio::File::for_path(&vc.as_ref()?.location);
        Some((RecentType::VersionControl, vec![location]))
    }

    fn set_labels(&self, labels: &[String]) {
        if let Some(label) = labels.first() {
            self.label.set_custom_label(Some(label.as_str()));
        }
    }

    fn on_file_changed(&self, path: &Path) {
        let (Some(vc), Some(iter)) = (self.vc.borrow().clone(), self.find_row(path)) else {
            return;
        };
        self.refresh_states(&vc, Some(path));
        self.set_entry(&iter, &vc, &vc.entry(path));
        self.update_sensitivity();
        self.update_neighbors();
    }

    fn on_selected(&self) {
        self.update_sensitivity();
    }
}

impl VcView {
    pub fn new() -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/vcview.ui"));
        let view = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            base: Base::default(),
            root: builder.object("root").unwrap(),
            tree: Tree::new(1),
            view: builder.object("treeview").unwrap(),
            label: builder.object("filelabel").unwrap(),
            open_button: builder.object("file_open_button0").unwrap(),
            selector: builder.object("combobox_vcs").unwrap(),
            candidates: RefCell::default(),
            vc: RefCell::default(),
            console: Console::new(builder.object("consoleview").unwrap()),
            console_box: builder.object("console_vbox").unwrap(),
            current: RefCell::default(),
            previous_change: RefCell::default(),
            next_change: RefCell::default(),
            populating: Cell::default(),
        });
        view.setup_actions();
        view.setup_view();
        for (key, object, property) in [
            (
                "vc-console-visible",
                view.console_box.upcast_ref::<glib::Object>(),
                "visible",
            ),
            (
                "vc-console-pane-position",
                builder
                    .object::<gtk::Paned>("vc_console_vpaned")
                    .unwrap()
                    .upcast_ref(),
                "position",
            ),
        ] {
            settings().bind(key, object, property).build();
        }
        view.update_sensitivity();
        view.update_neighbors();
        view
    }

    fn setup_actions(self: &Rc<Self>) {
        let actions: [(&str, fn(&Rc<Self>)); 18] = [
            ("clear-console", |v| v.console.view.buffer().set_text("")),
            ("compare", |v| {
                for path in v.selected_files() {
                    v.run_diff(&path);
                }
            }),
            ("find", |v| {
                v.view.emit_start_interactive_search();
            }),
            ("next-change", |v| v.go_to_change(true)),
            ("next-change-shortcut", |v| v.go_to_change(true)),
            ("previous-change", |v| v.go_to_change(false)),
            ("previous-change-shortcut", |v| v.go_to_change(false)),
            ("open-external", |v| {
                for path in v.selected_files() {
                    files::open_external(&gio::File::for_path(path), 0, &v.root);
                }
            }),
            ("refresh", |v| v.refresh()),
            ("vc-add", |v| v.run_action(Action::Add)),
            ("vc-unstage", |v| v.run_action(Action::Unstage)),
            ("vc-resolve", |v| v.run_action(Action::Resolve)),
            ("vc-revert", |v| v.run_action(Action::Revert)),
            ("vc-update", |v| v.run_action(Action::Update)),
            ("vc-commit", |v| {
                glib::spawn_future_local(v.clone().commit());
            }),
            ("vc-push", |v| {
                glib::spawn_future_local(v.clone().push());
            }),
            ("vc-remove", |v| {
                glib::spawn_future_local(v.clone().remove());
            }),
            ("vc-delete-locally", |v| {
                glib::spawn_future_local(v.clone().delete());
            }),
        ];
        let view = self;
        for (name, run) in actions {
            self.base.add_action(
                name,
                glib::clone!(
                    #[weak]
                    view,
                    move || run(&view)
                ),
            );
        }
        let active = settings().strv("vc-status-filters");
        for (filter, name) in STATUS_FILTERS {
            self.base.add_toggle(
                name,
                active.iter().any(|known| known == filter),
                glib::clone!(
                    #[weak]
                    view,
                    move |_| {
                        save_filters(
                            "vc-status-filters",
                            STATUS_FILTERS
                                .iter()
                                .filter(|(_, name)| view.base.action_state(name))
                                .map(|(filter, _)| *filter),
                        );
                        view.refresh();
                    }
                ),
            );
        }
        let console = gio::PropertyAction::new("vc-console-visible", &self.console_box, "visible");
        self.base.actions.add_action(&console);
    }

    fn setup_view(self: &Rc<Self>) {
        self.view
            .append_column(&tree::name_column(&gettext("Name"), 0));
        let columns: [(String, fn(&Row) -> String); 3] = [
            (gettext("Location"), |row| row.location.clone()),
            (gettext("Status"), |row| row.status.clone()),
            (gettext("Extra"), |row| row.extra.clone()),
        ];
        for (title, text) in columns {
            self.view.append_column(&tree::text_column(&title, text));
        }
        tree::setup_view(&self.view, &self.tree);

        let view = self;
        self.view.selection().connect_changed(glib::clone!(
            #[weak]
            view,
            move |_| view.update_sensitivity()
        ));
        self.view.connect_cursor_changed(glib::clone!(
            #[weak]
            view,
            move |_| view.on_cursor_changed()
        ));
        self.view.connect_row_activated(glib::clone!(
            #[weak]
            view,
            move |tree_view, path, _| {
                let Some(iter) = view.tree.store.iter(path) else {
                    return;
                };
                if !view.tree.store.iter_has_child(&iter) {
                    let item = view.tree.row(&iter).items[0].clone();
                    if let Some(path) = item.path.filter(|path| !item.is_dir && !path.is_dir()) {
                        view.run_diff(&path);
                    }
                } else if tree_view.row_expanded(path) {
                    tree_view.collapse_row(path);
                } else {
                    tree_view.expand_row(path, false);
                }
            }
        ));
        self.open_button.connect_selected(glib::clone!(
            #[weak]
            view,
            move |folder| {
                if let Some(path) = folder.path() {
                    view.set_location(&path);
                }
            }
        ));
        self.selector.connect_changed(glib::clone!(
            #[weak]
            view,
            move |_| {
                if !view.populating.get() {
                    view.select_vc();
                    view.load();
                }
            }
        ));
    }

    fn selected_files(&self) -> Vec<PathBuf> {
        tree::selected_rows(&self.view)
            .iter()
            .filter_map(|path| self.tree.path(&self.tree.store.iter(path)?, 0))
            .collect()
    }

    fn update_sensitivity(&self) {
        let selected: Vec<(PathBuf, FileState)> = tree::selected_rows(&self.view)
            .iter()
            .filter_map(|path| {
                let iter = self.tree.store.iter(path)?;
                Some((self.tree.path(&iter, 0)?, self.tree.state(&iter, 0)))
            })
            .collect();
        let vc = self.vc.borrow();
        let has_selection = !selected.is_empty();
        let is_root_selected = vc
            .as_ref()
            .is_none_or(|vc| selected.iter().any(|(path, _)| *path == vc.root));
        self.base.enable("compare", has_selection);
        self.base.enable("open-external", has_selection);
        self.base
            .enable("vc-delete-locally", has_selection && !is_root_selected);
        for (name, action) in [
            ("vc-add", Action::Add),
            ("vc-unstage", Action::Unstage),
            ("vc-commit", Action::Commit("")),
            ("vc-push", Action::Push),
            ("vc-remove", Action::Remove),
            ("vc-resolve", Action::Resolve),
            ("vc-revert", Action::Revert),
            ("vc-update", Action::Update),
        ] {
            let is_valid = vc
                .as_ref()
                .is_some_and(|vc| vc.is_valid_action(action, &selected));
            self.base.enable(name, is_valid);
        }
    }

    fn on_cursor_changed(&self) {
        let path = TreeViewExt::cursor(&self.view).0;
        // 変更のない範囲内での移動では、前後の変更は変化しない
        let is_unchanged = self
            .current
            .borrow()
            .as_ref()
            .zip(path.as_ref())
            .is_some_and(|(current, path)| {
                let iter = self.tree.store.iter(current);
                iter.is_some_and(|iter| !self.tree.state(&iter, 0).is_change())
                    && self
                        .previous_change
                        .borrow()
                        .as_ref()
                        .is_none_or(|p| p < path)
                    && self
                        .next_change
                        .borrow()
                        .as_ref()
                        .is_none_or(|next| path < next)
            });
        self.current.replace(path);
        if !is_unchanged {
            self.update_neighbors();
        }
    }

    fn update_neighbors(&self) {
        let current = self.current.borrow().clone();
        let (previous, next) = current
            .map(|path| self.tree.neighbor_changes(&path))
            .unwrap_or_default();
        self.base.enable("previous-change", previous.is_some());
        self.base.enable("next-change", next.is_some());
        self.previous_change.replace(previous);
        self.next_change.replace(next);
    }

    fn go_to_change(&self, forward: bool) {
        let target = if forward {
            &self.next_change
        } else {
            &self.previous_change
        };
        let Some(path) = target.borrow().clone() else {
            self.root.error_bell();
            return;
        };
        self.view.expand_to_path(&path);
        TreeViewExt::set_cursor(&self.view, &path, None, false);
    }

    fn find_row(&self, path: &Path) -> Option<gtk::TreeIter> {
        let mut candidates: Vec<_> = self.tree.store.iter_first().into_iter().collect();
        while let Some(iter) = candidates.pop() {
            let Some(known) = self.tree.path(&iter, 0) else {
                continue;
            };
            if known == path {
                return Some(iter);
            }
            if path.starts_with(&known) {
                candidates.extend(self.tree.children(&iter));
            }
        }
        None
    }
}

/// 読み込み
impl VcView {
    /// 対応するバージョン管理を検出し、内容を表示する
    pub fn set_location(&self, path: &Path) {
        self.detect(path);
        self.load();
    }

    /// 画面に表示せずに、1つのファイルを比較する
    pub fn compare_file(&self, path: &Path) {
        self.detect(path);
        let vc = self.vc.borrow().clone();
        if let Some(vc) = vc {
            // 競合しているファイルでは、比較の方法が異なる
            self.refresh_states(&vc, Some(path));
        }
        self.run_diff(path);
    }

    fn detect(&self, path: &Path) {
        // 削除されたファイルを指定した場合は、存在する最も近いフォルダを使用する
        let path = std::path::absolute(path).unwrap_or_else(|_| path.into());
        let folder = path
            .ancestors()
            .find(|path| path.is_dir())
            .unwrap_or(Path::new("/"));
        let mut candidates = vc::candidates(folder);
        let is_found = candidates.iter().any(|candidate| candidate.vc.is_some());
        let tooltip = if is_found {
            gettext("Choose which version control system to use")
        } else {
            candidates.insert(0, vc::null(folder));
            gettext("No valid version control system found in this folder")
        };
        self.selector.set_tooltip_text(Some(&tooltip));

        self.populating.set(true);
        let store = self
            .selector
            .model()
            .and_downcast::<gtk::ListStore>()
            .unwrap();
        store.clear();
        for candidate in &candidates {
            let enabled = candidate.vc.is_some();
            store.insert_with_values(None, &[(0, &candidate.label), (1, &enabled)]);
        }
        let current = self.vc.borrow().as_ref().map(|vc| vc.name());
        // 使用中のもの、または最も内側にあるリポジトリを選択する
        let is_current = |vc: &Vc| current.as_ref().is_some_and(|name| *name == vc.name());
        let enabled = candidates
            .iter()
            .enumerate()
            .filter_map(|(i, c)| Some((i, c.vc.as_ref()?)));
        let selected = enabled
            .min_by_key(|(_, vc)| {
                (
                    !is_current(vc),
                    std::cmp::Reverse(vc.root.components().count()),
                )
            })
            .map(|(index, _)| index as u32);
        self.candidates
            .replace(candidates.into_iter().map(|c| c.vc.map(Rc::new)).collect());
        self.selector.set_active(selected);
        self.populating.set(false);
        self.select_vc();
    }

    fn select_vc(&self) {
        let vc = self.selector.active().and_then(|index| {
            self.candidates
                .borrow()
                .get(index as usize)
                .cloned()
                .flatten()
        });
        if let Some(vc) = &vc {
            self.label
                .set_file(Some(&gio::File::for_path(&vc.location)));
            let name = vc.location.file_name().unwrap_or(vc.location.as_os_str());
            let heading = gettext("{vc} comparison:").replace("{vc}", &vc.name());
            let tooltip = [heading, vc.location.to_string_lossy().into_owned()];
            self.base
                .set_title(name.to_string_lossy().into_owned(), &tooltip);
        }
        self.vc.replace(vc);
    }

    fn refresh(&self) {
        let location = self.vc.borrow().as_ref().map(|vc| vc.location.clone());
        if let Some(location) = location {
            self.set_location(&location);
        }
    }

    fn refresh_states(&self, vc: &Vc, path: Option<&Path>) {
        if let Err(e) = vc.refresh(path) {
            self.console.write(&format!("{e}\n"), Some("error"));
            self.console_box.set_visible(true);
        }
    }

    fn load(&self) {
        self.base.stop();
        for slot in [&self.current, &self.previous_change, &self.next_change] {
            slot.take();
        }
        self.tree.store.clear();
        let Some(vc) = self.vc.borrow().clone() else {
            return;
        };
        let root = self.tree.append(None, [vc.location.clone()]);
        self.tree.update(&root, |row| {
            row.items[0].set_path_state(FileState::Normal, true, None)
        });
        self.view.selection().select_iter(&root);
        self.add_scan(&vc, &root, None);
    }

    fn add_scan(&self, vc: &Rc<Vc>, iter: &gtk::TreeIter, path: Option<PathBuf>) {
        let row = gtk::TreeRowReference::new(&self.tree.store, &self.tree.store.path(iter));
        let (Some(view), Some(row)) = (self.this.upgrade(), row) else {
            return;
        };
        let vc = vc.clone();
        let task = glib::clone!(
            #[weak]
            view,
            async move {
                view.base.set_progress(gettext("Scanning repository"));
                doc::yield_now().await;
                view.refresh_states(&vc, path.as_deref());
                view.scan(&vc, &row).await;
                view.update_sensitivity();
                view.on_cursor_changed();
                view.update_neighbors();
            }
        );
        doc::add_task(&view, task);
    }

    async fn scan(&self, vc: &Vc, row: &gtk::TreeRowReference) {
        let Some(iter) = row.path().and_then(|path| self.tree.store.iter(&path)) else {
            return;
        };
        let Some(base) = self.tree.path(&iter, 0) else {
            return;
        };
        if self.tree.store.iter_depth(&iter) == 0 {
            let summary = glib::markup_escape_text(&vc.push_summary()).to_string();
            self.tree.update(&iter, |row| row.extra = summary);
        }
        let is_flat = self.base.action_state("vc-flatten");
        let filters: Vec<&str> = STATUS_FILTERS[1..]
            .iter()
            .filter(|(_, action)| self.base.action_state(action))
            .map(|(filter, _)| *filter)
            .collect();
        let mut changed = Vec::new();
        let mut todo = vec![(iter, base.clone())];
        while let Some((parent, folder)) = todo.pop() {
            let relative = folder
                .strip_prefix(&base)
                .unwrap_or(&folder)
                .to_string_lossy();
            self.base
                .set_progress(gettext("Scanning %s").replace("%s", &relative));
            doc::yield_now().await;

            let mut entries = match vc.entries(&folder) {
                Ok(entries) => entries,
                Err(e) => {
                    glib::g_warning!("meld", "{}: {e}", folder.display());
                    Vec::new()
                }
            };
            entries.retain(|entry| filters.iter().any(|filter| entry.matches(filter)));
            entries.sort_by(|a, b| (!a.is_dir, &a.path).cmp(&(!b.is_dir, &b.path)));
            let mut folders = Vec::new();
            for entry in &entries {
                let is_ignored = entry.state == FileState::Ignored;
                let is_unchanged_folder = entry.is_dir
                    && entry.is_present()
                    && (is_ignored || entry.state == FileState::Normal);
                let child = if is_flat && is_unchanged_folder {
                    parent
                } else {
                    let child = self.tree.append(Some(&parent), [entry.path.clone()]);
                    self.set_entry(&child, vc, entry);
                    if is_flat { parent } else { child }
                };
                if entry.is_dir && !is_ignored {
                    folders.push((child, entry.path.clone()));
                }
            }
            // 表示順に処理するため、逆順に積む
            todo.extend(folders.into_iter().rev());
            if is_flat {
                continue;
            }
            if entries.is_empty() {
                self.tree.append_empty(&parent, &gettext("(Empty)"));
            } else if entries.iter().any(|entry| entry.state != FileState::Normal) {
                changed.push(parent);
            }
        }
        for iter in changed {
            self.view.expand_to_path(&self.tree.store.path(&iter));
        }
        let Some(path) = row.path() else { return };
        self.view.expand_row(&path, false);
        TreeViewExt::set_cursor(&self.view, &path, None, false);
    }

    fn set_entry(&self, iter: &gtk::TreeIter, vc: &Vc, entry: &Entry) {
        let parent = entry
            .path
            .parent()
            .and_then(|parent| parent.strip_prefix(&vc.location).ok());
        let location = parent.unwrap_or(Path::new("")).to_string_lossy();
        self.tree.update(iter, |row| {
            row.items[0].set_path_state(entry.state, entry.is_dir, None);
            row.location = glib::markup_escape_text(&location).into();
            row.status = entry.status();
            row.extra = glib::markup_escape_text(&entry.details).into();
        });
    }

    pub fn auto_compare(self: &Rc<Self>) {
        let view = self;
        let task = glib::clone!(
            #[weak]
            view,
            async move {
                for iter in view
                    .tree
                    .rows_in(&[FileState::Modified, FileState::Conflict])
                {
                    let path = view.tree.path(&iter, 0);
                    if let Some(path) = path.filter(|path| path.exists()) {
                        view.run_diff(&path);
                    }
                }
            }
        );
        doc::add_task(self, task);
    }

    /// フォルダの場合は、そのフォルダを新しいタブで開く
    pub fn run_diff(&self, path: &Path) {
        if path.is_dir() {
            let folder = vec![Some(gio::File::for_path(path))];
            self.base
                .emit(Event::CreateDiff(folder, DiffOptions::default()));
            return;
        }
        let Some(vc) = self.vc.borrow().clone() else {
            return;
        };
        let result = self
            .conflict_diff(&vc, path)
            .unwrap_or_else(|| self.repository_diff(&vc, path));
        match result {
            Ok((files, options)) => {
                let files = files
                    .iter()
                    .map(|path| Some(gio::File::for_path(path)))
                    .collect();
                self.base.emit(Event::CreateDiff(files, options));
            }
            Err(e) => {
                let message = gettext("There was a problem opening the file “%s”.");
                let message = message.replace("%s", &path.to_string_lossy());
                dialogs::error(&self.root, &message, &e.to_string());
            }
        }
    }

    fn meta(&self, labels: Vec<Option<String>>, tab_label: String) -> Meta {
        Meta {
            parent: self.this.upgrade(),
            prompt_resolve: false,
            labels,
            tab_label: Some(tab_label),
        }
    }

    fn repository_diff(
        &self,
        vc: &Vc,
        path: &Path,
    ) -> std::io::Result<(Vec<PathBuf>, DiffOptions)> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut files = vec![vc.repository_file(path)?, path.into()];
        let mut labels = vec![Some(gettext("%s — repository").replace("%s", &name)), None];
        let tab_label = if settings().boolean("vc-left-is-local") {
            files.reverse();
            labels.reverse();
            gettext("%s (working, repository)")
        } else {
            gettext("%s (repository, working)")
        };
        let meta = self.meta(labels, tab_label.replace("%s", &name));
        Ok((
            files,
            DiffOptions {
                meta: Some(meta),
                ..DiffOptions::default()
            },
        ))
    }

    /// 競合していない場合、または対応していない場合は None
    fn conflict_diff(
        &self,
        vc: &Vc,
        path: &Path,
    ) -> Option<std::io::Result<(Vec<PathBuf>, DiffOptions)>> {
        if vc.entry(path).state != FileState::Conflict {
            return None;
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut sides = [Conflict::Remote, Conflict::Merged, Conflict::Local];
        let mut labels = vec![
            Some(gettext("%s — remote").replace("%s", &name)),
            None,
            Some(gettext("%s — local").replace("%s", &name)),
        ];
        let tab_label = if settings().string("vc-merge-file-order") == "local-merge-remote" {
            sides.reverse();
            labels.reverse();
            gettext("%s (local, merge, remote)")
        } else {
            gettext("%s (remote, merge, local)")
        };
        let mut paths = Vec::new();
        for side in sides {
            match vc.conflict_file(path, side)? {
                Ok(version) => paths.push(version.path),
                Err(e) => return Some(Err(e)),
            }
        }
        let meta = Meta {
            prompt_resolve: true,
            ..self.meta(labels, tab_label.replace("%s", &name))
        };
        let options = DiffOptions {
            merge_output: Some(gio::File::for_path(path)),
            meta: Some(meta),
            ..DiffOptions::default()
        };
        Some(Ok((paths, options)))
    }
}

/// コマンドの実行
impl VcView {
    pub fn can_resolve(&self) -> bool {
        self.vc
            .borrow()
            .as_ref()
            .is_some_and(|vc| vc.supports(Action::Resolve))
    }

    /// 競合の解決を記録する。完了した後に、呼び出し元のタブを閉じることができる
    pub async fn resolve(&self, path: &Path) {
        let Some(vc) = self.vc.borrow().clone() else {
            return;
        };
        let tasks = vc.tasks(Action::Resolve, &[path.into()]);
        for task in &tasks {
            self.run_task(task).await;
        }
        if let Some(task) = tasks.first()
            && self.tree.store.iter_first().is_some()
        {
            self.refresh_folder(&task.dir);
        }
    }

    fn run_action(self: &Rc<Self>, action: Action) {
        let Some(vc) = self.vc.borrow().clone() else {
            return;
        };
        let tasks = vc.tasks(action, &self.selected_files());
        let mut dirs: Vec<PathBuf> = tasks.iter().map(|task| task.dir.clone()).collect();
        dirs.dedup();
        if tasks.is_empty() {
            return;
        }
        let view = self;
        let run = glib::clone!(
            #[weak]
            view,
            async move {
                for task in &tasks {
                    view.run_task(task).await;
                }
                glib::idle_add_local_once(glib::clone!(
                    #[weak]
                    view,
                    move || {
                        // 読み込み直すと待機中のコマンドが破棄される。その完了後に改めて読み込む
                        if !view.base.is_busy() {
                            dirs.iter().for_each(|dir| view.refresh_folder(dir));
                        }
                    }
                ));
            }
        );
        doc::add_task(self, run);
    }

    fn refresh_folder(&self, path: &Path) {
        if self.base.action_state("vc-flatten") {
            self.refresh();
            return;
        }
        let vc = self.vc.borrow().clone();
        let (Some(vc), Some(iter)) = (vc, self.find_row(path)) else {
            // リポジトリの一部だけを表示している場合は、ルートの行が存在しない
            self.refresh();
            return;
        };
        self.view.grab_focus();
        self.tree.clear_children(&iter);
        self.add_scan(&vc, &iter, Some(path.into()));
    }

    async fn run_task(&self, task: &Task) {
        let quote = |arg: &std::ffi::OsString| {
            let arg = arg.to_string_lossy();
            if arg.contains(char::is_whitespace) {
                format!("\"{arg}\"")
            } else {
                arg.into_owned()
            }
        };
        let text = task.args.iter().map(quote).collect::<Vec<_>>().join(" ");
        self.base.set_progress(text.clone());
        let text = format!("{text} (in {})\n", task.dir.display());
        self.console.write(&text, Some("command"));
        match self.spawn(task).await {
            Ok(true) => {}
            Ok(false) => self.console_box.set_visible(true),
            Err(e) => {
                let message = format!("While running '{text}'\nError: {}", e.message());
                dialogs::error(&self.root, "Error running command", &message);
                self.console.write("\n", None);
                self.console_box.set_visible(true);
            }
        }
    }

    async fn spawn(&self, task: &Task) -> Result<bool, glib::Error> {
        let launcher = gio::SubprocessLauncher::new(
            gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE,
        );
        launcher.set_cwd(&task.dir);
        let args: Vec<&OsStr> = task.args.iter().map(|arg| arg.as_os_str()).collect();
        let running = Running {
            process: launcher.spawn(&args)?,
            name: args[0].to_string_lossy().into(),
            console: self.console.clone(),
        };
        let process = &running.process;
        let (output, errors) = (
            process.stdout_pipe().unwrap(),
            process.stderr_pipe().unwrap(),
        );
        let (output, errors) = futures_util::join!(read_all(&output), self.print_errors(&errors));
        errors?;
        process.wait_future().await?;
        if !process.is_successful() {
            let text = format!("Exit code: {}\n", exit_status(process));
            self.console.write(&text, Some("error"));
        }
        let output = output?;
        self.console
            .write(&format!("{}\n", String::from_utf8_lossy(&output)), None);
        Ok(process.is_successful())
    }

    async fn print_errors(&self, stream: &gio::InputStream) -> Result<(), glib::Error> {
        let mut pending = Vec::new();
        loop {
            let bytes = stream
                .read_bytes_future(4096, glib::Priority::DEFAULT)
                .await?;
            pending.extend_from_slice(&bytes);
            // 文字の途中で区切られた場合は、残りを読み取るまで待つ
            let end = match std::str::from_utf8(&pending) {
                Err(e) if !bytes.is_empty() && e.error_len().is_none() => e.valid_up_to(),
                _ => pending.len(),
            };
            let text: Vec<u8> = pending.drain(..end).collect();
            if !text.is_empty() {
                let text = String::from_utf8_lossy(&text);
                self.console.write(&text, Some("error"));
            }
            if bytes.is_empty() {
                return Ok(());
            }
        }
    }

    async fn commit(self: Rc<Self>) {
        let Some(vc) = self.vc.borrow().clone() else {
            return;
        };
        let selected = self.selected_files();
        let names = match vc.files_to_commit(&selected) {
            Some(names) if names.is_empty() => vec![gettext("No files will be committed")],
            Some(names) => names,
            // 対象を選択していない場合に何がコミットされるかは、バージョン管理により異なる
            None => {
                let parent = common_parent(&selected);
                let name = |path: &PathBuf| path.strip_prefix(&parent).unwrap_or(path).to_owned();
                let names = selected.iter().map(name);
                names.map(|path| path.to_string_lossy().into()).collect()
            }
        };
        if let Some(message) = commit::ask_message(&self.root, &names, vc.commit_message()).await {
            self.run_action(Action::Commit(&message));
        }
    }

    async fn push(self: Rc<Self>) {
        let path = format!("{RESOURCE_BASE}/ui/push-dialog.ui");
        let dialog: adw::AlertDialog = gtk::Builder::from_resource(&path)
            .object("push-dialog")
            .unwrap();
        if dialog.choose_future(Some(&self.root)).await == "push" {
            self.run_action(Action::Push);
        }
    }

    async fn remove(self: Rc<Self>) {
        let has_folder = self.selected_files().iter().any(|path| path.is_dir());
        let is_confirmed = !has_folder
            || dialogs::confirm(
                &self.root,
                &gettext("Remove folder and all its files?"),
                &gettext(
                    "This will remove all selected files and folders, and all files within any \
                     selected folders, from version control.",
                ),
                &gettext("_Remove"),
                true,
            )
            .await;
        if is_confirmed {
            self.run_action(Action::Remove);
        }
    }

    async fn delete(self: Rc<Self>) {
        let files = self.selected_files();
        let parent = common_parent(&files);
        for path in files.into_iter().rev() {
            match files::trash_or_confirm(path.clone(), &self.root).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    let message = gettext("Error deleting {}");
                    let message = message.replace("{}", &path.to_string_lossy());
                    dialogs::error(&self.root, &message, &e);
                    break;
                }
            }
        }
        self.refresh_folder(&parent);
    }
}

async fn read_all(stream: &gio::InputStream) -> Result<Vec<u8>, glib::Error> {
    let mut contents = Vec::new();
    loop {
        let bytes = stream
            .read_bytes_future(4096, glib::Priority::DEFAULT)
            .await?;
        if bytes.is_empty() {
            return Ok(contents);
        }
        contents.extend_from_slice(&bytes);
    }
}

/// すべてのパスを含むフォルダ。1つの場合は、その親フォルダ
fn common_parent(paths: &[PathBuf]) -> PathBuf {
    let parents: Vec<&Path> = paths.iter().filter_map(|path| path.parent()).collect();
    let mut common = parents.first().copied().unwrap_or(Path::new(""));
    while !parents.iter().all(|parent| parent.starts_with(common)) {
        common = common.parent().unwrap_or(Path::new(""));
    }
    common.into()
}

/// 端末のように、等幅フォントで揃えて表示する幅を返す
pub fn text_width(widget: &impl IsA<gtk::Widget>, columns: i32) -> i32 {
    let metrics = widget.pango_context().metrics(None, None);
    columns * metrics.approximate_char_width() / pango::SCALE
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1つの場合は親フォルダ、フォルダとその内容の場合は、フォルダの親を返す
    #[test]
    fn common_parents() {
        for (paths, expected) in [
            (&["/r"][..], "/"),
            (&["/r/a/x", "/r/a/y"], "/r/a"),
            (&["/r/foo", "/r/foobar"], "/r"),
            (&["/r/a", "/r/a/x"], "/r"),
            (&[], ""),
        ] {
            let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
            assert_eq!(common_parent(&paths), Path::new(expected), "{paths:?}");
        }
    }
}
