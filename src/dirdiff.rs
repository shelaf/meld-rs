// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/dirdiff.py を Rust へ移植したもの

#![allow(deprecated)]

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use fancy_regex::Regex;
use gettextrs::gettext;
use gtk::{gdk, gio, glib, prelude::*};

use crate::archive;
use crate::compare::{Comparison, Listing, Options, compare, copy_file, copy_tree};
use crate::config::RESOURCE_BASE;
use crate::dialogs;
use crate::doc::{self, Base, DiffOptions, Doc, Event, Visibility};
use crate::files;
use crate::filters::FilterEntry;
use crate::matchers::myers::Tag;
use crate::misc::shorten_names;
use crate::recent::RecentType;
use crate::settings::{bind_view, meld_settings, settings};
use crate::tree::{self, FileState, Item, Row, Tree};
use crate::widgets::chunk_map::{ChunkMap, Span};
use crate::widgets::file_button::FileButton;
use crate::widgets::msg_area::MsgArea;
use crate::widgets::path_label::PathLabel;
use crate::widgets::tree_view::MeldTreeView;

/// 表示する状態の操作名と設定値
const STATUS_FILTERS: [(&str, &str); 3] = [
    ("folder-status-same", "normal"),
    ("folder-status-new", "new"),
    ("folder-status-modified", "modified"),
];

/// 名前が対応しないファイルを比較するために、先に選択したもの
struct Mark {
    pane: usize,
    row: gtk::TreeRowReference,
}

#[derive(Default)]
struct ScanErrors {
    invalid: Vec<(usize, String)>,
    shadowed: Vec<(usize, String)>,
    /// 対応する名前を比較できるように、すべてのペインに表示する
    whitespace: Vec<Vec<String>>,
}

pub struct DirDiff {
    this: Weak<Self>,
    base: Base,
    root: gtk::Box,
    toolbar: gtk::Widget,
    panes: usize,
    folders: RefCell<Vec<Option<gio::File>>>,
    custom_labels: RefCell<Vec<String>>,
    tree: Tree,
    views: Vec<MeldTreeView>,
    /// 名前以外の列
    columns: Vec<Vec<(&'static str, gtk::TreeViewColumn)>>,
    msg_areas: Vec<MsgArea>,
    labels: Vec<PathLabel>,
    open_buttons: Vec<FileButton>,
    chunk_maps: Vec<ChunkMap>,
    spans: Vec<RefCell<Option<Vec<Span>>>>,
    name_filters: RefCell<Vec<FilterEntry>>,
    text_filters: RefCell<Vec<FilterEntry>>,
    pane: Cell<usize>,
    /// 処理中または待機中の走査の数
    scans: Cell<usize>,
    mark: RefCell<Option<Mark>>,
    current: RefCell<Option<gtk::TreePath>>,
    previous_change: RefCell<Option<gtk::TreePath>>,
    next_change: RefCell<Option<gtk::TreePath>>,
    /// 親を閉じて再び開いた場合に復元する、展開された行
    expanded: RefCell<HashSet<String>>,
    /// 他のペインへの操作の反映が、再び伝わることを防ぐ
    syncing: Cell<bool>,
}

fn active_strings(filters: &[FilterEntry]) -> Vec<String> {
    filters
        .iter()
        .filter(|entry| entry.active)
        .filter_map(|entry| Some(entry.filter.as_ref()?.as_str().to_string()))
        .collect()
}

fn format_time(time: i64, format: &str) -> String {
    let time = glib::DateTime::from_unix_local(time);
    let text = time.and_then(|time| time.format(format));
    text.map(|text| glib::markup_escape_text(&text).into())
        .unwrap_or_default()
}

fn format_size(size: u64) -> String {
    let mut value = size as f64;
    for unit in ["B", "kB", "MB", "GB", "TB", "PB"] {
        if value <= 1000.0 || unit == "PB" {
            let decimals = usize::from(unit != "B");
            return format!("{value:.decimals$} {unit}");
        }
        value /= 1000.0;
    }
    unreachable!()
}

fn format_mode(mode: u32) -> String {
    (0..9)
        .map(|i| {
            if mode >> (8 - i) & 1 == 1 {
                ["r", "w", "x"][i % 3]
            } else {
                "-"
            }
        })
        .collect()
}

fn info_columns(pane: usize) -> Vec<(&'static str, gtk::TreeViewColumn)> {
    let column = |title: &str, format: fn(&Item) -> Option<String>| {
        tree::text_column(title, move |row: &Row| {
            row.items.get(pane).and_then(format).unwrap_or_default()
        })
    };
    vec![
        (
            "size",
            column(&gettext("Size"), |item| item.size.map(format_size)),
        ),
        (
            "modification time",
            column(&gettext("Modification time"), |item| {
                item.mtime
                    .map(|time| format_time(time, "%a %d %b %Y %H:%M:%S"))
            }),
        ),
        (
            "iso-time",
            column(&gettext("Modification time (ISO)"), |item| {
                item.mtime
                    .map(|time| format_time(time, "%Y-%m-%dT%H:%M:%S"))
            }),
        ),
        (
            "permissions",
            column(&gettext("Permissions"), |item| item.mode.map(format_mode)),
        ),
    ]
}

impl Doc for DirDiff {
    fn base(&self) -> &Base {
        &self.base
    }

    fn root(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn visibility(&self) -> Visibility {
        Visibility {
            folder: true,
            ..Visibility::default()
        }
    }

    fn toolbar(&self) -> Option<gtk::Widget> {
        Some(self.toolbar.clone())
    }

    fn comparison(&self) -> Option<(RecentType, Vec<gio::File>)> {
        let folders = self
            .folders
            .borrow()
            .iter()
            .cloned()
            .collect::<Option<_>>()?;
        Some((RecentType::Folder, folders))
    }

    fn set_labels(&self, labels: &[String]) {
        for (widget, label) in self.labels.iter().zip(labels) {
            if !label.is_empty() {
                widget.set_custom_label(Some(label.as_str()));
            }
        }
        self.custom_labels.replace(labels.to_vec());
        self.recompute_label();
    }

    fn on_file_changed(&self, path: &Path) {
        for pane in 0..self.panes {
            if let Some(iter) = self.find_row(pane, path) {
                self.update_row(&iter);
            }
        }
        self.update_neighbors();
    }

    fn on_selected(&self) {
        self.views[self.pane.get()].grab_focus();
    }
}

impl DirDiff {
    pub fn new(folders: Vec<Option<gio::File>>) -> Rc<Self> {
        let panes = folders.len();
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/dirdiff.ui"));
        fn objects<T: IsA<glib::Object>>(builder: &gtk::Builder, name: &str, n: usize) -> Vec<T> {
            (0..n)
                .map(|i| builder.object(format!("{name}{i}")).unwrap())
                .collect()
        }
        for (names, count, used) in [
            (["vbox", "pane_actionbar", "chunkmap"].as_slice(), 3, panes),
            (&["linkmap", "dummy_toolbar_linkmap"], 2, panes - 1),
        ] {
            for name in names {
                let widgets = objects::<gtk::Widget>(&builder, name, count);
                for (i, widget) in widgets.iter().enumerate() {
                    widget.set_visible(i < used);
                }
            }
        }
        let actions =
            gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/dirdiff-actions.ui"));
        let settings = meld_settings();
        let diff = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            base: Base::default(),
            root: builder.object("root").unwrap(),
            toolbar: actions.object("view-toolbar").unwrap(),
            panes,
            folders: RefCell::new(folders),
            custom_labels: RefCell::default(),
            tree: Tree::new(panes),
            views: objects(&builder, "treeview", panes),
            columns: (0..panes).map(info_columns).collect(),
            msg_areas: objects(&builder, "msgarea_mgr", panes),
            labels: objects(&builder, "folder_label", panes),
            open_buttons: objects(&builder, "folder_open_button", panes),
            chunk_maps: objects(&builder, "chunkmap", panes),
            spans: (0..panes).map(|_| RefCell::default()).collect(),
            name_filters: RefCell::new(settings.file_filters()),
            text_filters: RefCell::new(settings.text_filters()),
            pane: Cell::default(),
            scans: Cell::default(),
            mark: RefCell::default(),
            current: RefCell::default(),
            previous_change: RefCell::default(),
            next_change: RefCell::default(),
            expanded: RefCell::default(),
            syncing: Cell::default(),
        });
        diff.setup_actions(&builder);
        diff.setup_settings();
        diff.setup_views(&builder);
        diff.load_folders();
        diff
    }

    fn setup_actions(self: &Rc<Self>, builder: &gtk::Builder) {
        let actions: [(&str, fn(&Rc<Self>)); 19] = [
            ("find", |d| {
                d.views[d.pane.get()].emit_start_interactive_search();
            }),
            ("folder-collapse", Self::collapse_selected),
            ("folder-expand", |d| {
                for path in d.selected() {
                    d.view().expand_row(&path, true);
                }
            }),
            ("folder-compare", |d| {
                for iter in d.selected_iters() {
                    d.open_row(&iter);
                }
            }),
            ("folder-mark", Self::mark_selected),
            ("folder-compare-marked", Self::compare_marked),
            ("folder-copy-left", |d| {
                d.copy_selected(d.pane.get().checked_sub(1))
            }),
            ("folder-copy-right", |d| {
                d.copy_selected(Some(d.pane.get() + 1))
            }),
            ("swap-2-panes", |d| {
                d.folders.borrow_mut().reverse();
                d.load_folders();
            }),
            ("folder-delete", Self::delete_selected),
            ("next-change", |d| d.go_to_change(true)),
            ("next-change-shortcut", |d| d.go_to_change(true)),
            ("previous-change", |d| d.go_to_change(false)),
            ("previous-change-shortcut", |d| d.go_to_change(false)),
            ("next-pane", |d| d.focus_pane((d.pane.get() + 1) % d.panes)),
            ("previous-pane", |d| {
                d.focus_pane((d.pane.get() + d.panes - 1) % d.panes)
            }),
            ("open-external", |d| {
                for path in d.selected_files() {
                    files::open_external(&gio::File::for_path(path), 0, &d.root);
                }
            }),
            ("refresh", |d| d.load_folders()),
            ("copy-file-paths", |d| {
                let paths: Vec<String> = d
                    .selected_files()
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                if !paths.is_empty() {
                    d.root.clipboard().set_text(&paths.join("\n"));
                }
            }),
        ];
        let diff = self;
        for (name, run) in actions {
            self.base.add_action(
                name,
                glib::clone!(
                    #[weak]
                    diff,
                    move || run(&diff)
                ),
            );
        }
        self.base.enable("swap-2-panes", self.panes == 2);

        let active = settings().strv("folder-status-filters");
        let refresh = || {
            glib::clone!(
                #[weak]
                diff,
                move |_: bool| diff.load_folders()
            )
        };
        for (name, status) in STATUS_FILTERS {
            self.base
                .add_toggle(name, active.iter().any(|s| s == status), refresh());
        }
        self.base.add_toggle("folder-ignore-case", false, refresh());
        self.base
            .add_toggle("folder-normalize-encoding", false, refresh());
        self.setup_name_filters();

        let revealer: gtk::Revealer = builder.object("overview_map_revealer").unwrap();
        let toolbar_revealer: gtk::Revealer = builder.object("toolbar_sourcemap_revealer").unwrap();
        // 2つの部品を同時に切り替えるため、片方を基準とする
        revealer
            .bind_property("reveal-child", &toolbar_revealer, "reveal-child")
            .sync_create()
            .build();
        bind_view(&revealer, &[("show-overview-map", "reveal-child")]);
        let action = gio::PropertyAction::new("show-overview-map", &revealer, "reveal-child");
        self.base.actions.add_action(&action);
    }

    fn setup_name_filters(self: &Rc<Self>) {
        let filters = self.name_filters.borrow().clone();
        for (index, filter) in filters.iter().enumerate() {
            let diff = self;
            let name = format!("folder-custom-filter-{index}");
            self.base.add_toggle(
                &name,
                filter.active,
                glib::clone!(
                    #[weak]
                    diff,
                    move |active| {
                        diff.name_filters.borrow_mut()[index].active = active;
                        diff.load_folders();
                    }
                ),
            );
            self.base.enable(&name, filter.filter.is_some());
        }
    }

    fn setup_settings(self: &Rc<Self>) {
        let diff = self;
        let shared = meld_settings();
        let handler = shared.connect_closure(
            "file-filters-changed",
            false,
            glib::closure_local!(
                #[weak]
                diff,
                move |_: glib::Object| {
                    let filters = meld_settings().file_filters();
                    let old = diff.name_filters.replace(filters.clone());
                    diff.setup_name_filters();
                    if active_strings(&old) != active_strings(&filters) {
                        diff.load_folders();
                    }
                }
            ),
        );
        self.base.keep_handler(&shared, handler);
        let handler = shared.connect_closure(
            "text-filters-changed",
            false,
            glib::closure_local!(
                #[weak]
                diff,
                move |_: glib::Object| {
                    let filters = meld_settings().text_filters();
                    let old = diff.text_filters.replace(filters.clone());
                    if active_strings(&old) != active_strings(&filters) {
                        diff.load_folders();
                    }
                }
            ),
        );
        self.base.keep_handler(&shared, handler);
        let handler = settings().connect_changed(
            None,
            glib::clone!(
                #[weak]
                diff,
                move |_, key| match key {
                    "folder-shallow-comparison"
                    | "folder-time-resolution"
                    | "folder-filter-text"
                    | "ignore-blank-lines" => diff.load_folders(),
                    "folder-columns" => diff.update_columns(),
                    _ => {}
                }
            ),
        );
        self.base.keep_handler(&settings(), handler);
    }

    fn setup_views(self: &Rc<Self>, builder: &gtk::Builder) {
        let diff = self;
        for (pane, view) in self.views.iter().enumerate() {
            view.append_column(&tree::name_column(&gettext("Name"), pane));
            for (_, column) in &self.columns[pane] {
                view.append_column(column);
            }
            tree::setup_view(view, &self.tree);
            view.selection().set_mode(gtk::SelectionMode::Multiple);
            view.selection().connect_changed(glib::clone!(
                #[weak]
                diff,
                move |_| {
                    if diff.pane.get() == pane {
                        diff.update_sensitivity();
                    }
                }
            ));
            view.connect_cursor_changed(glib::clone!(
                #[weak]
                diff,
                move |_| {
                    if diff.pane.get() == pane {
                        diff.on_cursor_changed();
                    }
                }
            ));
            view.connect_row_activated(glib::clone!(
                #[weak]
                diff,
                move |_, path, _| diff.activate_row(pane, path)
            ));
            view.connect_row_expanded(glib::clone!(
                #[weak]
                diff,
                move |_, iter, path| diff.on_row_expanded(pane, iter, path)
            ));
            view.connect_row_collapsed(glib::clone!(
                #[weak]
                diff,
                move |_, _, path| {
                    if let Some(path) = path.to_str() {
                        diff.expanded.borrow_mut().remove(path.as_str());
                    }
                    diff.clear_spans();
                    diff.sync_views(pane, |view| {
                        view.collapse_row(path);
                    });
                }
            ));

            let focus = gtk::EventControllerFocus::new();
            focus.connect_enter(glib::clone!(
                #[weak]
                diff,
                move |_| diff.on_focus(pane)
            ));
            view.add_controller(focus);
            let keys = gtk::EventControllerKey::new();
            keys.connect_key_pressed(glib::clone!(
                #[weak]
                diff,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, key, _, modifiers| {
                    let target = match key {
                        gdk::Key::Left => pane.checked_sub(1),
                        gdk::Key::Right => Some(pane + 1),
                        _ => return glib::Propagation::Proceed,
                    };
                    // Alt+Left などは、ファイルを複製する操作に使用する
                    if modifiers.intersects(gdk::ModifierType::ALT_MASK) {
                        return glib::Propagation::Proceed;
                    }
                    if let Some(target) = target.filter(|target| *target < diff.panes) {
                        diff.focus_pane(target);
                    }
                    glib::Propagation::Stop
                }
            ));
            view.add_controller(keys);

            self.open_buttons[pane].connect_selected(glib::clone!(
                #[weak]
                diff,
                move |folder| {
                    diff.folders.borrow_mut()[pane] = Some(folder);
                    diff.load_folders();
                }
            ));
            self.chunk_maps[pane].set_rows(glib::clone!(
                #[weak]
                diff,
                #[upgrade_or_default]
                move || diff.spans(pane)
            ));

            let scrolled: gtk::ScrolledWindow =
                builder.object(format!("scrolledwindow{pane}")).unwrap();
            for vertical in [true, false] {
                let adjustment = |window: &gtk::ScrolledWindow| {
                    if vertical {
                        window.vadjustment()
                    } else {
                        window.hadjustment()
                    }
                };
                let others: Vec<gtk::Adjustment> = (0..self.panes)
                    .filter(|other| *other != pane)
                    .map(|other| {
                        adjustment(&builder.object(format!("scrolledwindow{other}")).unwrap())
                    })
                    .collect();
                adjustment(&scrolled).connect_value_changed(glib::clone!(
                    #[weak]
                    diff,
                    move |adjustment| {
                        if diff.syncing.replace(true) {
                            return;
                        }
                        let value = adjustment.value().trunc();
                        others.iter().for_each(|other| other.set_value(value));
                        diff.syncing.set(false);
                    }
                ));
            }
        }
        for name in ["linkmap0", "linkmap1"] {
            let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(glib::clone!(
                #[weak]
                diff,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _, dy| {
                    diff.go_to_change(dy > 0.0);
                    glib::Propagation::Stop
                }
            ));
            builder
                .object::<gtk::Widget>(name)
                .unwrap()
                .add_controller(scroll);
        }

        let clear = || {
            glib::clone!(
                #[weak]
                diff,
                move || diff.clear_spans()
            )
        };
        let (changed, inserted, deleted) = (clear(), clear(), clear());
        self.tree
            .store
            .connect_row_changed(move |_, _, _| changed());
        self.tree
            .store
            .connect_row_inserted(move |_, _, _| inserted());
        self.tree.store.connect_row_deleted(glib::clone!(
            #[weak]
            diff,
            move |_, _| {
                // 後続の行の位置が変化する
                diff.expanded.borrow_mut().clear();
                deleted();
            }
        ));
        self.update_columns();
    }

    fn update_columns(&self) {
        let configured: Vec<(String, bool)> =
            settings().value("folder-columns").get().unwrap_or_default();
        for (view, columns) in self.views.iter().zip(&self.columns) {
            let mut last = view.column(0);
            for (_, column) in columns {
                column.set_visible(false);
            }
            for (name, visible) in &configured {
                let Some((_, column)) = columns.iter().find(|(known, _)| known == name) else {
                    continue;
                };
                column.set_visible(*visible);
                view.move_column_after(column, last.as_ref());
                last = Some(column.clone());
            }
            view.set_headers_visible(configured.iter().any(|(_, visible)| *visible));
        }
    }

    fn view(&self) -> &MeldTreeView {
        &self.views[self.pane.get()]
    }

    fn sync_views(&self, source: usize, run: impl Fn(&MeldTreeView)) {
        if self.syncing.replace(true) {
            return;
        }
        for (_, view) in self
            .views
            .iter()
            .enumerate()
            .filter(|(pane, _)| *pane != source)
        {
            run(view);
        }
        self.syncing.set(false);
    }

    /// 複数の変更をまとめて見つけられるように、同じ状態が連続する範囲を1つにする
    fn spans(&self, pane: usize) -> Vec<Span> {
        if let Some(spans) = &*self.spans[pane].borrow() {
            return spans.clone();
        }
        let mut states = Vec::new();
        let mut rows: Vec<gtk::TreeIter> = self.tree.store.iter_first().into_iter().collect();
        while let Some(iter) = rows.pop() {
            states.push(self.tree.state(&iter, pane));
            let has_child = self.tree.store.iter_has_child(&iter);
            if has_child && self.views[pane].row_expanded(&self.tree.store.path(&iter)) {
                let children: Vec<_> = self.tree.children(&iter).collect();
                rows.extend(children.into_iter().rev());
            }
        }
        let total = states.len() as f64;
        let mut start = 0;
        let mut spans = Vec::new();
        for run in states.chunk_by(|a, b| a == b) {
            let end = start + run.len();
            let tag = match run[0] {
                FileState::New => Some(Some(Tag::Insert)),
                FileState::Modified => Some(Some(Tag::Replace)),
                FileState::Error => Some(None),
                _ => None,
            };
            if let Some(tag) = tag {
                spans.push((tag, start as f64 / total, end as f64 / total));
            }
            start = end;
        }
        self.spans[pane].replace(Some(spans.clone()));
        spans
    }

    fn clear_spans(&self) {
        for (spans, map) in self.spans.iter().zip(&self.chunk_maps) {
            spans.take();
            map.queue_draw();
        }
    }
}

/// 走査
impl DirDiff {
    fn load_folders(&self) {
        let folders = self.folders.borrow().clone();
        let parent = files::shared_parent(&folders);
        for ((label, button), folder) in self.labels.iter().zip(&self.open_buttons).zip(&folders) {
            label.set_file(folder.as_ref());
            label.set_parent_file(parent.as_ref());
            button.set_file(folder.as_ref());
        }
        self.recompute_label();
        self.base.stop();
        self.scans.set(0);
        for slot in [&self.current, &self.previous_change, &self.next_change] {
            slot.take();
        }
        self.mark.take();
        self.tree.store.clear();
        self.msg_areas.iter().for_each(MsgArea::clear);
        self.pane.set(0);

        let paths: Option<Vec<PathBuf>> = folders
            .iter()
            .map(|folder| folder.as_ref()?.path())
            .collect();
        // すべてのペインのフォルダが選択されるまでは、比較を開始しない
        if let Some(paths) = paths {
            let root = self.tree.append(None, paths);
            self.update_row(&root);
            self.scan(&root);
        }
        self.update_sensitivity();
    }

    fn recompute_label(&self) {
        let mut names: Vec<String> = self
            .folders
            .borrow()
            .iter()
            .map(|folder| match folder {
                Some(folder) => archive::location_in_archive(folder)
                    .map_or_else(|| files::path_or_uri(folder), |(name, _)| name),
                None => gettext("No folder"),
            })
            .collect();
        let custom = self.custom_labels.borrow();
        let short = if custom.is_empty() {
            shorten_names(&names)
        } else {
            for (name, label) in names.iter_mut().zip(custom.iter()) {
                if !label.is_empty() {
                    name.clone_from(label);
                }
            }
            names.clone()
        };
        names.insert(0, gettext("Folder comparison:"));
        self.base.set_title(short.join(" : "), &names);
    }

    /// 以下の内容をすべて読み込み直す
    fn scan(&self, iter: &gtk::TreeIter) {
        self.tree.clear_children(iter);
        if self.scans.get() == 0 {
            self.tree.update(iter, |row| {
                for item in &mut row.items {
                    let text =
                        gettext("{folder_name} (scanning…)").replace("{folder_name}", &item.text);
                    *item = Item {
                        path: item.path.take(),
                        state: FileState::Scanning,
                        text,
                        is_dir: true,
                        ..Item::default()
                    };
                }
            });
        } else {
            self.update_row(iter);
        }
        self.scans.set(self.scans.get() + 1);
        let path = self.tree.store.path(iter);
        let Some(root) = gtk::TreeRowReference::new(&self.tree.store, &path) else {
            return;
        };
        let Some(diff) = self.this.upgrade() else {
            return;
        };
        let task = glib::clone!(
            #[weak]
            diff,
            async move { diff.run_scan(root).await }
        );
        doc::add_task(&diff, task);
    }

    fn iter_of(&self, row: &gtk::TreeRowReference) -> Option<gtk::TreeIter> {
        self.tree.store.iter(&row.path()?)
    }

    async fn run_scan(&self, reference: gtk::TreeRowReference) {
        for view in &self.views {
            view.selection().unselect_all();
        }
        self.base
            .set_progress(gettext("Scanning {folder}").replace("{folder}", ""));
        doc::yield_now().await;

        let mut errors = ScanErrors {
            whitespace: vec![Vec::new(); self.panes],
            ..ScanErrors::default()
        };
        let mut changed: Vec<gtk::TreeIter> = Vec::new();
        // 前の走査により、対象の行が削除されていることがある
        let mut todo: Vec<gtk::TreeIter> = self.iter_of(&reference).into_iter().collect();
        let base = todo
            .first()
            .and_then(|iter| self.tree.path(iter, 0))
            .unwrap_or_default();
        let mut links = HashSet::new();
        while let Some(iter) = todo.pop() {
            let roots: Vec<PathBuf> = self.tree.paths(&iter).into_iter().flatten().collect();
            if !roots.iter().any(|root| root.is_dir()) {
                continue;
            }
            let folder = roots[0]
                .strip_prefix(&base)
                .unwrap_or(&roots[0])
                .to_string_lossy();
            self.base
                .set_progress(gettext("Scanning {folder}").replace("{folder}", &folder));
            doc::yield_now().await;

            let (dirs, listed_files, mut different) =
                self.list_folders(&iter, &roots, &mut links, &mut errors);
            let dirs = self.filter_rows(&roots, dirs);
            let listed_files = self.filter_rows(&roots, listed_files);
            let is_empty = dirs.is_empty() && listed_files.is_empty();
            let mut children = Vec::new();
            for (names, is_dir) in dirs
                .into_iter()
                .map(|names| (names, true))
                .chain(listed_files.into_iter().map(|names| (names, false)))
            {
                let paths = roots.iter().zip(names).map(|(root, name)| root.join(name));
                let child = self.tree.append(Some(&iter), paths);
                different |= self.update_row(&child);
                if is_dir {
                    children.push(child);
                }
            }
            // 表示順に処理するため、逆順に積む
            todo.extend(children.into_iter().rev());
            if is_empty {
                self.finish_empty(&iter, &roots, &mut changed);
            }
            // 空のフォルダは削除されている場合があるため、子の有無で確認する
            if different && self.tree.store.iter_has_child(&iter) {
                changed.push(iter);
            }
        }

        let root = self.iter_of(&reference);
        let is_top = root.is_some_and(|root| self.tree.store.iter_depth(&root) == 0);
        self.show_scan_result(&errors, is_top && changed.is_empty());
        self.views[0].expand_to_path(&gtk::TreePath::new_first());
        for iter in changed {
            self.views[0].expand_to_path(&self.tree.store.path(&iter));
        }

        self.scans.set(self.scans.get().saturating_sub(1));
        self.current.take();
        if let Some(root) = root {
            if self.scans.get() == 0 {
                self.update_row(&root);
            }
            TreeViewExt::set_cursor(self.view(), &self.tree.store.path(&root), None, false);
        }
        self.update_sensitivity();
    }

    /// 表示する内容のないフォルダを、設定に応じて取り除く
    fn finish_empty(
        &self,
        iter: &gtk::TreeIter,
        roots: &[PathBuf],
        changed: &mut Vec<gtk::TreeIter>,
    ) {
        let message = gettext("empty folder");
        let store = &self.tree.store;
        if store.iter_has_child(iter) {
            // 読み取りのエラーが表示されている
            return;
        }
        if self.base.action_state("folder-status-same") || !roots.iter().all(|root| root.is_dir()) {
            self.tree.append_empty(iter, &message);
            return;
        }
        let mut iter = *iter;
        while !store.iter_has_child(&iter) {
            let Some(parent) = store.iter_parent(&iter) else {
                self.tree.append_empty(&iter, &message);
                return;
            };
            changed.pop_if(|last| store.path(last) == store.path(&iter));
            store.remove(&iter);
            iter = parent;
        }
    }

    /// 各ペインのフォルダの内容を、名前で対応付ける
    #[allow(clippy::type_complexity)]
    fn list_folders(
        &self,
        iter: &gtk::TreeIter,
        roots: &[PathBuf],
        links: &mut HashSet<(u64, u64)>,
        errors: &mut ScanErrors,
    ) -> (Vec<Vec<String>>, Vec<Vec<String>>, bool) {
        let listing = || {
            Listing::new(
                self.panes,
                self.base.action_state("folder-ignore-case"),
                self.base.action_state("folder-normalize-encoding"),
            )
        };
        let (mut dirs, mut listed_files) = (listing(), listing());
        let filters = self.name_filters.borrow();
        let ignore_symlinks = settings().boolean("folder-ignore-symlinks");
        let mut different = false;
        for (pane, root) in roots.iter().enumerate().filter(|(_, root)| root.is_dir()) {
            let entries =
                fs::read_dir(root).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
            let entries = match entries {
                Ok(entries) => entries,
                Err(e) => {
                    self.tree.append_error(iter, pane, &e.to_string());
                    different = true;
                    continue;
                }
            };
            for entry in entries {
                let name = match entry.file_name().into_string() {
                    Ok(name) => name,
                    Err(name) => {
                        let path = root.join(name).to_string_lossy().into_owned();
                        errors.invalid.push((pane, path));
                        continue;
                    }
                };
                if filters
                    .iter()
                    .any(|filter| filter.active && filter.is_match(&name))
                {
                    continue;
                }
                let path = entry.path();
                let metadata = match path.symlink_metadata() {
                    Ok(metadata) if !metadata.is_symlink() => metadata,
                    Ok(_) if ignore_symlinks => continue,
                    Ok(link) => {
                        // 循環するリンクをたどり続けないようにする
                        if !links.insert((link.dev(), link.ino())) {
                            continue;
                        }
                        match path.metadata() {
                            Ok(metadata) => metadata,
                            Err(e) => {
                                let message = match e.kind() {
                                    io::ErrorKind::NotFound => format!("{name}: Dangling symlink"),
                                    _ => format!("{name}: {e}"),
                                };
                                self.tree.append_error(iter, pane, &message);
                                different = true;
                                continue;
                            }
                        }
                    }
                    Err(e) => {
                        self.tree.append_error(iter, pane, &format!("{name}: {e}"));
                        continue;
                    }
                };
                if metadata.is_dir() {
                    dirs.add(pane, name);
                } else if metadata.is_file() {
                    listed_files.add(pane, name);
                }
            }
        }
        for listing in [&dirs, &listed_files] {
            for (pane, hidden, shown) in &listing.shadowed {
                let path = |name: &String| roots[*pane].join(name).to_string_lossy().into_owned();
                let message = gettext("“{first_file}” hidden by “{second_file}”")
                    .replace("{first_file}", &path(hidden))
                    .replace("{second_file}", &path(shown));
                errors.shadowed.push((*pane, message));
            }
            for name in &listing.whitespace {
                for (paths, root) in errors.whitespace.iter_mut().zip(roots) {
                    paths.push(root.join(name).to_string_lossy().into_owned());
                }
            }
        }
        (dirs.rows(), listed_files.rows(), different)
    }

    fn compare(&self, paths: &[PathBuf]) -> Comparison {
        let settings = settings();
        let options = Options {
            shallow: settings.boolean("folder-shallow-comparison"),
            time_resolution_ns: settings.int("folder-time-resolution").into(),
            apply_text_filters: settings.boolean("folder-filter-text"),
            ignore_blank_lines: settings.boolean("ignore-blank-lines"),
        };
        let filters = self.text_filters.borrow();
        let regexes: Vec<Regex> = filters
            .iter()
            .filter(|f| f.active)
            .filter_map(|f| f.filter.clone())
            .collect();
        compare(paths, &regexes, options)
    }

    fn filter_rows(&self, roots: &[PathBuf], rows: Vec<Vec<String>>) -> Vec<Vec<String>> {
        let shown = STATUS_FILTERS.map(|(name, _)| self.base.action_state(name));
        let [same, new, modified] = shown;
        rows.into_iter()
            .filter(|names| {
                let mut present: Vec<PathBuf> = roots
                    .iter()
                    .zip(names)
                    .map(|(root, name)| root.join(name))
                    .collect();
                present.retain(|path| path.exists());
                // フォルダは、内容が空の場合にのみ走査の後で取り除く
                if present.iter().all(|path| path.is_dir()) || shown == [true; 3] {
                    return true;
                }
                if present.len() == 1 {
                    return new;
                }
                let is_same = matches!(
                    self.compare(&present),
                    Comparison::Same | Comparison::SameFiltered
                );
                if present.len() == roots.len() {
                    return if is_same { same } else { modified };
                }
                // 3つのうち2つだけにあり、内容も異なる場合は、追加と変更の両方とみなす
                new || (modified && !is_same)
            })
            .collect()
    }

    fn show_scan_result(&self, errors: &ScanErrors, is_identical: bool) {
        if self.show_errors(errors) {
            return;
        }
        let folders = self.folders.borrow();
        let duplicate = folders.iter().enumerate().find_map(|(i, folder)| {
            let folder = folder.as_ref()?;
            folders[..i]
                .iter()
                .flatten()
                .any(|other| other.equal(folder))
                .then_some(folder)
        });
        if let Some(folder) = duplicate {
            let message = gettext("Folder {} is being compared to itself")
                .replace("{}", &files::path_or_uri(folder));
            self.show_message(Some("dialog-warning-symbolic"), &message, "");
        } else if is_identical {
            let is_active = |filters: &RefCell<Vec<FilterEntry>>| {
                filters.borrow().iter().any(|filter| filter.active)
            };
            let is_shallow = settings().boolean("folder-shallow-comparison");
            let mut notes = vec![if is_shallow {
                gettext(
                    "Scanned files in folders appear identical, but contents have not been scanned.",
                )
            } else {
                gettext("Contents of scanned files in folders are identical.")
            }];
            if is_active(&self.name_filters) {
                notes.push(gettext(
                    "File filters are in use, so not all files have been scanned.",
                ));
            }
            if !is_shallow && is_active(&self.text_filters) {
                notes.push(gettext(
                    "Text filters are in use and may be masking content differences.",
                ));
            }
            self.show_message(
                None,
                &gettext("Folders have no differences"),
                &notes.join(" "),
            );
        }
    }

    /// 閉じる操作は、すべてのペインに反映する
    fn show_message(&self, icon: Option<&str>, primary: &str, secondary: &str) {
        let hide = gettext("Hi_de");
        for area in &self.msg_areas {
            let areas: Vec<_> = self.msg_areas.iter().map(|area| area.downgrade()).collect();
            let buttons = [(&*hide, gtk::ResponseType::Close)];
            area.show(icon, primary, Some(secondary), &buttons, move |_| {
                areas
                    .iter()
                    .filter_map(|area| area.upgrade())
                    .for_each(|area| area.clear());
            });
        }
    }

    fn show_errors(&self, errors: &ScanErrors) -> bool {
        let of_pane = |errors: &[(usize, String)], pane| -> Vec<String> {
            errors
                .iter()
                .filter(|(p, _)| *p == pane)
                .map(|(_, text)| text.clone())
                .collect()
        };
        let mut has_error = false;
        for (pane, area) in self.msg_areas.iter().enumerate() {
            let sections = [
                (
                    gettext("Files with invalid encodings found"),
                    gettext(
                        "Some files were in an incorrect encoding. The names are something like:",
                    ),
                    of_pane(&errors.invalid, pane),
                ),
                (
                    gettext("Files hidden by case insensitive comparison"),
                    gettext(
                        "You are running a case insensitive comparison on a case sensitive \
                         filesystem. The following files in this folder are hidden:",
                    ),
                    of_pane(&errors.shadowed, pane),
                ),
                (
                    gettext("Files had mismatched leading or trailing whitespace"),
                    gettext(
                        "This comparison found some files that differed only in leading or \
                         trailing whitespace. Their names appear as:",
                    ),
                    errors.whitespace[pane].clone(),
                ),
            ];
            let mut found: Vec<_> = sections
                .into_iter()
                .filter(|(_, _, names)| !names.is_empty())
                .collect();
            let messages: Vec<String> = found
                .iter()
                .map(|(_, note, names)| format!("{note}\n{}", names.join("\n")))
                .collect();
            let header = match found.len() {
                0 => continue,
                1 => found.remove(0).0,
                _ => gettext("Multiple errors occurred while scanning this folder"),
            };
            area.show_dismissable("dialog-error-symbolic", &header, &messages.join("\n\n"));
            has_error = true;
        }
        has_error
    }

    /// 行の状態を更新し、内容が異なるかどうかを返す
    fn update_row(&self, iter: &gtk::TreeIter) -> bool {
        let paths: Vec<PathBuf> = self.tree.paths(iter).into_iter().flatten().collect();
        if paths.len() != self.panes {
            return false;
        }
        let metadata: Vec<_> = paths.iter().map(|path| path.metadata().ok()).collect();
        let present: Vec<PathBuf> = paths
            .iter()
            .zip(&metadata)
            .filter(|(_, metadata)| metadata.is_some())
            .map(|(path, _)| path.clone())
            .collect();
        let is_all = present.len() == paths.len();
        let state = match self.compare(&present) {
            Comparison::Same if is_all => FileState::Normal,
            Comparison::SameFiltered if is_all => FileState::NoChange,
            Comparison::Same | Comparison::SameFiltered => FileState::New,
            Comparison::Error => FileState::Error,
            Comparison::Different => FileState::Modified,
        };
        let is_dir =
            |metadata: &Option<fs::Metadata>| metadata.as_ref().is_some_and(|m| m.is_dir());
        let any_dir = metadata.iter().any(is_dir);
        let is_root = self.tree.store.iter_depth(iter) == 0;
        let marked_pane =
            self.mark.borrow().as_ref().and_then(|mark| {
                (mark.row.path()? == self.tree.store.path(iter)).then_some(mark.pane)
            });
        self.tree.update(iter, |row| {
            for (pane, (item, metadata)) in row.items.iter_mut().zip(&metadata).enumerate() {
                let Some(metadata) = metadata else {
                    item.set_path_state(FileState::NonExist, any_dir, None);
                    (item.size, item.mtime, item.mode) = (None, None, None);
                    continue;
                };
                let link = fs::read_link(&paths[pane]).ok();
                let text = match &link {
                    Some(target) => {
                        let name = paths[pane]
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy();
                        Some(format!("{name} ⟶ {}", target.to_string_lossy()))
                    }
                    None if is_root => {
                        archive::location_in_archive(&gio::File::for_path(&paths[pane]))
                            .map(|(name, _)| name)
                    }
                    None => None,
                };
                let text = text.map(|text| glib::markup_escape_text(&text).into());
                item.set_path_state(state, metadata.is_dir(), text);
                if marked_pane == Some(pane) {
                    item.icon = Some("checkbox-checked-symbolic");
                } else if link.is_some() {
                    item.icon = Some("symbolic-link-symbolic");
                }
                item.size = Some(metadata.len());
                item.mtime = Some(metadata.mtime());
                item.mode = Some(metadata.mode());
            }
        });
        !matches!(state, FileState::Normal | FileState::NoChange)
    }

    fn find_row(&self, pane: usize, path: &Path) -> Option<gtk::TreeIter> {
        let mut iter = self.tree.store.iter_first()?;
        let relative = path.strip_prefix(self.tree.path(&iter, pane)?).ok()?;
        for part in relative {
            iter = self.tree.children(&iter).find(|child| {
                let path = self.tree.path(child, pane);
                path.is_some_and(|path| path.file_name() == Some(part))
            })?;
        }
        Some(iter)
    }
}

/// 選択と移動
impl DirDiff {
    fn selected(&self) -> Vec<gtk::TreePath> {
        tree::selected_rows(self.view())
    }

    fn selected_iters(&self) -> Vec<gtk::TreeIter> {
        self.selected()
            .iter()
            .filter_map(|path| self.tree.store.iter(path))
            .collect()
    }

    fn selected_files(&self) -> Vec<PathBuf> {
        let pane = self.pane.get();
        self.selected_iters()
            .iter()
            .filter_map(|iter| self.tree.path(iter, pane))
            .collect()
    }

    fn on_focus(&self, pane: usize) {
        let old = self.pane.replace(pane);
        if old != pane {
            self.views[old].selection().unselect_all();
        }
        self.update_sensitivity();
        self.on_cursor_changed();
    }

    /// 選択した行を維持して、別のペインに移動する
    fn focus_pane(&self, pane: usize) {
        let selected = self.selected();
        self.view().selection().unselect_all();
        let view = &self.views[pane];
        view.grab_focus();
        if let Some(first) = selected.first() {
            TreeViewExt::set_cursor(view, first, None, false);
            for path in &selected {
                view.selection().select_path(path);
            }
        }
    }

    fn update_sensitivity(&self) {
        let pane = self.pane.get();
        let selected = self.selected_iters();
        let has_selection = !selected.is_empty();
        let is_valid = has_selection
            && self.scans.get() == 0
            && selected.iter().all(|iter| {
                let state = self.tree.state(iter, pane);
                !matches!(
                    state,
                    FileState::Error | FileState::NonExist | FileState::Empty
                )
            });
        let has_child = matches!(&*selected, [iter] if self.tree.store.iter_has_child(iter));
        let has_mark = self
            .mark
            .borrow()
            .as_ref()
            .is_some_and(|mark| mark.pane != pane);
        for (name, enabled) in [
            ("folder-collapse", has_child),
            ("folder-expand", has_child),
            ("folder-compare", has_selection),
            ("folder-mark", has_selection),
            ("folder-compare-marked", has_selection && has_mark),
            ("folder-delete", is_valid),
            ("folder-copy-left", is_valid && pane > 0),
            ("folder-copy-right", is_valid && pane + 1 < self.panes),
            ("open-external", is_valid),
        ] {
            self.base.enable(name, enabled);
        }
    }

    fn on_cursor_changed(&self) {
        let Some(path) = TreeViewExt::cursor(self.view()).0 else {
            self.current.take();
            self.base.enable("previous-change", false);
            self.base.enable("next-change", false);
            return;
        };
        // 変更のない範囲内での移動では、前後の変更は変化しない
        let is_unchanged = self.current.borrow().as_ref().is_some_and(|current| {
            let iter = self.tree.store.iter(current);
            iter.is_some_and(|iter| !self.tree.state(&iter, 0).is_change())
                && self
                    .previous_change
                    .borrow()
                    .as_ref()
                    .is_none_or(|previous| *previous < path)
                && self
                    .next_change
                    .borrow()
                    .as_ref()
                    .is_none_or(|next| path < *next)
        });
        self.current.replace(Some(path));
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
        self.view().expand_to_path(&path);
        TreeViewExt::set_cursor(self.view(), &path, None, false);
    }

    fn on_row_expanded(&self, pane: usize, iter: &gtk::TreeIter, path: &gtk::TreePath) {
        if let Some(path) = path.to_str() {
            self.expanded.borrow_mut().insert(path.into());
        }
        self.clear_spans();
        for child in self.tree.children(iter) {
            let path = self.tree.store.path(&child);
            let is_expanded = path
                .to_str()
                .is_some_and(|path| self.expanded.borrow().contains(path.as_str()));
            if is_expanded {
                self.views[pane].expand_row(&path, false);
            }
        }
        self.sync_views(pane, |view| {
            view.expand_row(path, false);
        });
    }

    fn collapse_selected(self: &Rc<Self>) {
        let Some(iter) = self.selected_iters().into_iter().next() else {
            return;
        };
        // 内側のフォルダから閉じる
        let depth = self.tree.store.iter_depth(&iter);
        let rows: Vec<gtk::TreeIter> = self
            .tree
            .after(&iter)
            .take_while(|row| self.tree.store.iter_depth(row) > depth)
            .filter(|row| self.tree.store.iter_has_child(row))
            .collect();
        for row in std::iter::once(iter)
            .chain(rows)
            .collect::<Vec<_>>()
            .iter()
            .rev()
        {
            self.view().collapse_row(&self.tree.store.path(row));
        }
    }

    fn activate_row(&self, pane: usize, path: &gtk::TreePath) {
        let Some(iter) = self.tree.store.iter(path) else {
            return;
        };
        let paths = self.tree.paths(&iter);
        // このペインに存在しない場合は、隣のペインの種類で判定する
        let order = [[0, 1, 2], [1, 2, 0], [2, 1, 0]][pane];
        let existing = order
            .iter()
            .filter_map(|pane| paths.get(*pane)?.as_ref())
            .find(|path| path.exists());
        let Some(existing) = existing else { return };
        let view = &self.views[pane];
        if !existing.is_dir() {
            self.open_row(&iter);
        } else if view.row_expanded(path) {
            view.collapse_row(path);
        } else {
            view.expand_row(path, false);
        }
    }
}

/// ファイルの操作
impl DirDiff {
    fn open_row(&self, iter: &gtk::TreeIter) {
        let paths: Vec<PathBuf> = self.tree.paths(iter).into_iter().flatten().collect();
        let Some(first) = paths.iter().find(|path| path.exists()) else {
            return;
        };
        let is_dir = first.is_dir();
        let targets = paths
            .iter()
            .map(|path| {
                let is_target = path.exists() && path.is_dir() == is_dir;
                is_target.then(|| gio::File::for_path(path))
            })
            .collect();
        self.base
            .emit(Event::CreateDiff(targets, DiffOptions::default()));
    }

    pub fn auto_compare(self: &Rc<Self>) {
        let diff = self;
        let task = glib::clone!(
            #[weak]
            diff,
            async move {
                for iter in diff.tree.rows_in(&[FileState::Modified]) {
                    diff.open_row(&iter);
                }
            }
        );
        doc::add_task(self, task);
    }

    fn mark_selected(self: &Rc<Self>) {
        let Some(path) = self.selected().into_iter().next() else {
            return;
        };
        let Some(row) = gtk::TreeRowReference::new(&self.tree.store, &path) else {
            return;
        };
        let old = self.mark.replace(Some(Mark {
            pane: self.pane.get(),
            row,
        }));
        for iter in [
            self.tree.store.iter(&path),
            old.and_then(|old| self.iter_of(&old.row)),
        ]
        .iter()
        .flatten()
        {
            self.update_row(iter);
        }
        self.update_sensitivity();
    }

    fn compare_marked(self: &Rc<Self>) {
        let marked = self.mark.borrow().as_ref().and_then(|mark| {
            Some((
                mark.pane,
                self.tree.path(&self.iter_of(&mark.row)?, mark.pane)?,
            ))
        });
        let selected = self.selected_files().into_iter().next();
        let (Some((marked_pane, marked)), Some(selected)) = (marked, selected) else {
            return;
        };
        // ペインの順序を維持する
        let paths = if self.pane.get() < marked_pane {
            [selected, marked]
        } else {
            [marked, selected]
        };
        if paths.iter().all(|path| path.exists()) {
            let targets = paths
                .iter()
                .map(|path| Some(gio::File::for_path(path)))
                .collect();
            self.base
                .emit(Event::CreateDiff(targets, DiffOptions::default()));
        }
    }

    /// 処理中に行が変化しても対象を特定できるように、下の行から順に参照を返す
    fn selected_references(&self) -> Vec<gtk::TreeRowReference> {
        self.selected()
            .iter()
            .rev()
            .filter_map(|path| gtk::TreeRowReference::new(&self.tree.store, path))
            .collect()
    }

    fn copy_selected(self: &Rc<Self>, target: Option<usize>) {
        let Some(target) = target.filter(|target| *target < self.panes) else {
            return;
        };
        let source = self.pane.get();
        let rows = self.selected_references();
        let diff = self.clone();
        glib::spawn_future_local(async move {
            for row in rows {
                let Some(iter) = diff.iter_of(&row) else {
                    continue;
                };
                let paths = (diff.tree.path(&iter, source), diff.tree.path(&iter, target));
                let (Some(from), Some(to)) = paths else {
                    continue;
                };
                if from.is_dir() && to.exists() && !diff.confirm_replace(&to).await {
                    continue;
                }
                if let Err(e) = copy_path(&from, &to) {
                    let message = gettext("Couldn’t copy {source}\nto {dest}.\n\n{error}")
                        .replace("{source}", &from.to_string_lossy())
                        .replace("{dest}", &to.to_string_lossy())
                        .replace("{error}", &e.to_string());
                    dialogs::error(&diff.root, &gettext("Error copying file"), &message);
                }
                // 確認の間に、再読み込みにより行が削除されることがある
                let Some(iter) = diff.iter_of(&row) else {
                    continue;
                };
                if from.is_dir() {
                    diff.scan(&iter);
                } else {
                    diff.update_with_parents(&iter);
                }
            }
            diff.update_neighbors();
            diff.update_sensitivity();
        });
    }

    async fn confirm_replace(&self, target: &Path) -> bool {
        let name = |path: Option<&Path>| path.unwrap_or(target).to_string_lossy().into_owned();
        let folder = target.file_name().unwrap_or_default().to_string_lossy();
        let secondary = gettext(
            "Another folder with the same name already exists in “%s”.\nIf you replace the \
             existing folder, all files in it will be lost.",
        );
        dialogs::confirm(
            &self.root,
            &gettext("Replace folder “%s”?").replace("%s", &folder),
            &secondary.replace("%s", &name(target.parent())),
            &gettext("_Replace"),
            true,
        )
        .await
    }

    /// 新しく作成された親フォルダの状態も更新する
    fn update_with_parents(&self, iter: &gtk::TreeIter) {
        let store = &self.tree.store;
        for iter in std::iter::successors(Some(*iter), |iter| store.iter_parent(iter)) {
            self.update_row(&iter);
        }
    }

    fn delete_selected(self: &Rc<Self>) {
        let pane = self.pane.get();
        let rows = self.selected_references();
        let diff = self.clone();
        glib::spawn_future_local(async move {
            for row in rows {
                let Some(iter) = diff.iter_of(&row) else {
                    continue;
                };
                let Some(path) = diff.tree.path(&iter, pane) else {
                    continue;
                };
                match files::trash_or_confirm(path.clone(), &diff.root).await {
                    Ok(true) => diff.on_deleted(&row),
                    Ok(false) => break,
                    Err(e) => {
                        let message = gettext("Error deleting {}");
                        let message = message.replace("{}", &path.to_string_lossy());
                        dialogs::error(&diff.root, &message, &e);
                        break;
                    }
                }
            }
        });
    }

    fn on_deleted(&self, row: &gtk::TreeRowReference) {
        let Some(iter) = self.iter_of(row) else {
            return;
        };
        let path = self.tree.store.path(&iter);
        if self
            .tree
            .paths(&iter)
            .iter()
            .flatten()
            .any(|path| path.exists())
        {
            self.update_row(&iter);
            // 他のペインに残る内容の状態も変化する
            let depth = self.tree.store.iter_depth(&iter);
            let children: Vec<_> = self
                .tree
                .after(&iter)
                .take_while(|row| self.tree.store.iter_depth(row) > depth)
                .collect();
            children.iter().for_each(|child| {
                self.update_row(child);
            });
        } else {
            self.tree.store.remove(&iter);
            if let Some(path) = self.tree.nearest(&path) {
                TreeViewExt::set_cursor(self.view(), &path, None, false);
            }
        }
        self.update_neighbors();
        self.update_sensitivity();
    }
}

fn copy_path(source: &Path, target: &Path) -> io::Result<()> {
    if source.is_dir() {
        return copy_tree(source, target);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    copy_file(source, target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_formats() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(1000), "1000 B");
        assert_eq!(format_size(1001), "1.0 kB");
        assert_eq!(format_size(2_500_000), "2.5 MB");
        assert_eq!(format_mode(0o100_754), "rwxr-xr--");
    }
}
