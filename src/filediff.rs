// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/filediff.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::mpsc;
use std::time::Duration;

use adw::prelude::*;
use futures_util::StreamExt;
use futures_util::future::{Either, select};
use gettextrs::gettext;
use gtk::{gdk, gio, glib};
use sourceview5 as gsv;
use sourceview5::prelude::*;

use crate::buffer::{BufferEdit, FilteredLines, MeldBuffer, RawLines};
use crate::config::RESOURCE_BASE;
use crate::dialogs;
use crate::doc::{self, Base, Doc, Event, Meta, State, Visibility};
use crate::files;
use crate::filters::FilterEntry;
use crate::matchers::differ::{ChunkChanges, Differ, LineSource, MergedChunk, diff_all};
use crate::matchers::merge::{merge_2_files, merge_3_files};
use crate::matchers::myers::{DiffChunk, Tag, inline_opcodes};
use crate::misc::{all_same, calc_syncpoint, shorten_names};
use crate::recent::RecentType;
use crate::settings::{bind_view, meld_settings, settings};
use crate::style;
use crate::syncpoints::{SyncAction, Syncpoints};
use crate::undo::{CheckpointChanges, Edit, EditKind, UndoSequence};
use crate::widgets::action_gutter::{ActionGutter, ActionMode, ChunkAction};
use crate::widgets::chunk_map::ChunkMap;
use crate::widgets::file_button::FileButton;
use crate::widgets::find_bar::FindBar;
use crate::widgets::gutter_renderer::LineRenderer;
use crate::widgets::link_map::LinkMap;
use crate::widgets::msg_area::{MessageId, MsgArea};
use crate::widgets::path_label::PathLabel;
use crate::widgets::source_view::MeldSourceView;
use crate::widgets::status_bar::StatusBar;
use crate::widgets::{Comparison, PaneChunks};

/// これより長い行は、描画で応答しなくなる可能性があるため確認なしに読み込まない
const LINE_LENGTH_LIMIT: i32 = 16 * 1024;
/// 行内の比較を行う文字数の上限
const INLINE_LIMIT: usize = 20000;
/// 比較がこの時間を超えた場合は、画面を操作できるように、完了を待たずに処理を戻す
const COMPARE_WAIT: Duration = Duration::from_millis(50);
const LEFT: isize = -1;
const RIGHT: isize = 1;

type Mtime = Option<(u64, u32)>;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum LoadState {
    #[default]
    Empty,
    Loading,
    Finished,
    Error,
}

/// ペインに表示しているファイル
#[derive(Default)]
struct FileInfo {
    file: RefCell<Option<gio::File>>,
    /// 保存先が読み込み元と異なる場合のファイル
    save_file: RefCell<Option<gio::File>>,
    label: RefCell<Option<String>>,
    source: RefCell<gsv::File>,
    state: Cell<LoadState>,
    monitor: RefCell<Option<gio::FileMonitor>>,
    /// 読み込みまたは保存を行った時点の更新日時
    mtime: Cell<Mtime>,
    disk_mtime: Cell<Mtime>,
}

fn query_mtime(file: &gio::File) -> Mtime {
    let attributes = "time::modified,time::modified-usec";
    let info = file
        .query_info(
            attributes,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    Some((
        info.attribute_uint64("time::modified"),
        info.attribute_uint32("time::modified-usec"),
    ))
}

impl FileInfo {
    fn file(&self) -> Option<gio::File> {
        self.file.borrow().clone()
    }

    fn target(&self) -> Option<gio::File> {
        self.save_file.borrow().clone().or_else(|| self.file())
    }

    fn label(&self) -> String {
        // TRANSLATORS: This is the label of a new, currently-unnamed file.
        self.label
            .borrow()
            .clone()
            .unwrap_or_else(|| gettext("<unnamed>"))
    }

    fn encoding(&self) -> Option<gsv::Encoding> {
        self.source.borrow().property("encoding")
    }

    fn reset(&self, file: &gio::File) {
        let same = self
            .file
            .borrow()
            .as_ref()
            .is_some_and(|old| old.equal(file));
        if !same {
            self.label.replace(Some(file.parse_name().into()));
        }
        let source = gsv::File::new();
        source.set_location(Some(file));
        self.source.replace(source);
        self.file.replace(Some(file.clone()));
        self.save_file.take();
        self.state.set(LoadState::Loading);
        self.update_mtime();
    }

    fn update_mtime(&self) {
        let mtime = self.file.borrow().as_ref().and_then(query_mtime);
        self.mtime.set(mtime);
        self.disk_mtime.set(mtime);
    }

    fn writable(&self) -> bool {
        let Some(target) = self.target() else {
            return false;
        };
        let attribute = gio::FILE_ATTRIBUTE_ACCESS_CAN_WRITE;
        match target.query_info(
            attribute,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        ) {
            // 途中までの内容や、変換に失敗した内容で上書きしない
            Ok(info) => info.boolean(attribute) && self.state.get() != LoadState::Error,
            Err(e) => e.matches(gio::IOErrorEnum::NotFound),
        }
    }

    /// シンボリックリンクなど、異なるパスが指す同一のファイルを識別する
    fn file_id(&self) -> Option<glib::GString> {
        let attribute = gio::FILE_ATTRIBUTE_ID_FILE;
        let flags = gio::FileQueryInfoFlags::NONE;
        let info = self
            .file()?
            .query_info(attribute, flags, gio::Cancellable::NONE)
            .ok()?;
        info.attribute_string(attribute)
    }
}

pub fn guess_language(file: &gio::File) -> Option<gsv::Language> {
    let attribute = gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE;
    let info = file
        .query_info(
            attribute,
            gio::FileQueryInfoFlags::NONE,
            gio::Cancellable::NONE,
        )
        .ok()?;
    gsv::LanguageManager::default()
        .guess_language(file.basename().as_deref(), info.content_type().as_deref())
}

/// 設定で優先するエンコードが指定されている場合の候補
fn candidate_encodings() -> Vec<gsv::Encoding> {
    let charsets: Vec<String> = settings().get("detect-encodings");
    let mut encodings: Vec<_> = charsets
        .iter()
        .filter_map(|charset| gsv::Encoding::from_charset(charset))
        .collect();
    if !encodings.is_empty() {
        encodings.extend(gsv::Encoding::default_candidates());
    }
    encodings
}

enum LoadError {
    LongLine(String),
    Loader(glib::Error),
}

/// Rust のバインディングに含まれない関数を補う
fn set_candidate_encodings(loader: &gsv::FileLoader, encodings: &[gsv::Encoding]) {
    // SAFETY: loader はリストを複製する。GtkSourceEncoding は GtkSourceView が所有する定数であり、
    // 呼び出しの後も有効
    unsafe {
        let mut list = std::ptr::null_mut();
        for encoding in encodings.iter().rev() {
            list = glib::ffi::g_slist_prepend(list, encoding.as_ptr().cast());
        }
        gsv::ffi::gtk_source_file_loader_set_candidate_encodings(loader.as_ptr(), list);
        glib::ffi::g_slist_free(list);
    }
}

/// 押されている修飾キー
#[derive(Clone, Copy, Default)]
struct Modifiers {
    shift: bool,
    control: bool,
}

#[derive(Clone, Copy, Default)]
struct Cursor {
    pane: usize,
    offset: i32,
    line: usize,
    prev: Option<usize>,
    next: Option<usize>,
    prev_conflict: Option<usize>,
    next_conflict: Option<usize>,
}

/// 行内比較の対象とする1組の範囲
struct Highlight {
    other: usize,
    chunk: DiffChunk,
    marks: [(gtk::TextMark, gtk::TextMark); 2],
    texts: [glib::GString; 2],
    clear: bool,
}

pub struct FileDiff {
    this: Weak<Self>,
    base: Base,
    root: gtk::Box,
    toolbar: gtk::Widget,
    num_panes: usize,
    auto_merge: bool,
    comparison: Rc<Comparison>,
    views: Vec<MeldSourceView>,
    buffers: Vec<MeldBuffer>,
    infos: Vec<FileInfo>,
    adjustments: Vec<(gtk::Adjustment, gtk::Adjustment)>,
    msg_areas: Vec<MsgArea>,
    labels: Vec<PathLabel>,
    open_buttons: Vec<FileButton>,
    save_buttons: Vec<gtk::Button>,
    readonly_toggles: Vec<gtk::ToggleButton>,
    status_bars: Vec<StatusBar>,
    chunk_maps: Vec<ChunkMap>,
    link_maps: Vec<LinkMap>,
    /// 変更元と変更先のペイン番号を伴う
    gutters: Vec<(ActionGutter, usize, usize)>,
    find_bar: Rc<FindBar>,
    undo: RefCell<UndoSequence>,
    syncpoints: Syncpoints,
    text_filters: RefCell<Vec<FilterEntry>>,
    meta: RefCell<Meta>,
    middle_saved: Cell<bool>,
    cursor: Cell<Cursor>,
    /// 最後にフォーカスのあったペイン
    focus: Cell<Option<usize>>,
    modifiers: Cell<Modifiers>,
    /// 編集を比較結果と履歴へ反映する。読み込み中は無効にする
    live: Cell<bool>,
    replaying: Cell<bool>,
    /// 読み込み後の最初の比較の実行中
    first_compare: Cell<bool>,
    /// 編集の回数。別スレッドでの比較中に内容が変化したかどうかの判定に使用する
    edits: Cell<usize>,
    /// 終了していない user action の数
    open_actions: Vec<Cell<i32>>,
    hscroll_lock: Cell<bool>,
    vscroll_lock: Cell<bool>,
    force_highlight: Cell<bool>,
    force_load: Cell<bool>,
}

impl Doc for FileDiff {
    fn base(&self) -> &Base {
        &self.base
    }

    fn root(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn visibility(&self) -> Visibility {
        Visibility {
            text: true,
            conflicts: self.num_panes == 3,
            ..Default::default()
        }
    }

    fn toolbar(&self) -> Option<gtk::Widget> {
        Some(self.toolbar.clone())
    }

    fn comparison(&self) -> Option<(RecentType, Vec<gio::File>)> {
        let kind = if self.auto_merge {
            RecentType::Merge
        } else {
            RecentType::File
        };
        Some((
            kind,
            self.infos
                .iter()
                .map(FileInfo::file)
                .collect::<Option<_>>()?,
        ))
    }

    fn set_labels(&self, labels: &[String]) {
        for ((info, widget), label) in self.infos.iter().zip(&self.labels).zip(labels) {
            if !label.is_empty() {
                info.label.replace(Some(label.clone()));
                widget.set_custom_label(Some(label.as_str()));
            }
        }
        self.recompute_label();
    }

    fn on_selected(&self) {
        if let Some(pane) = self.focus.get() {
            self.views[pane].grab_focus();
        }
    }

    fn stop(&self) {
        // 読み込みを中断すると、途中までの内容が残る
        if !self.is_loading() {
            self.first_compare.set(false);
            self.base.stop_current();
        }
    }

    fn request_close(&self) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        glib::spawn_future_local(async move { this.confirm_close().await });
    }
}

impl FileDiff {
    pub fn new(num_panes: usize, auto_merge: bool) -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filediff.ui"));
        fn objects<T: IsA<glib::Object>>(builder: &gtk::Builder, name: &str, n: usize) -> Vec<T> {
            (0..n)
                .map(|i| builder.object(format!("{name}{i}")).unwrap())
                .collect()
        }
        for (names, used) in [
            (
                ["file_toolbar", "vbox", "sourcemap", "statusbar", "chunkmap"].as_slice(),
                num_panes,
            ),
            (&["linkmap", "dummy_toolbar_linkmap"], num_panes - 1),
            (
                &["actiongutter", "dummy_toolbar_actiongutter"],
                (num_panes - 1) * 2,
            ),
        ] {
            for name in names {
                let widgets =
                    (0..).map_while(|i| builder.object::<gtk::Widget>(format!("{name}{i}")));
                for (i, widget) in widgets.enumerate() {
                    widget.set_visible(i < used);
                }
            }
        }

        let actions =
            gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filediff-actions.ui"));
        let menus = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filediff-menus.ui"));
        let copy_menu: gio::MenuModel = menus.object("file-copy-actions-menu").unwrap();
        let copy_button: gtk::MenuButton = actions.object("copy_action_button").unwrap();
        copy_button.set_popover(Some(&gtk::PopoverMenu::from_model(Some(&copy_menu))));

        let views: Vec<MeldSourceView> = objects(&builder, "textview", num_panes);
        let buffers: Vec<MeldBuffer> = views.iter().map(|view| view.meld_buffer()).collect();
        let find_bar = FindBar::new(&views);
        let grid: gtk::Grid = builder.object("grid").unwrap();
        grid.attach(&find_bar.root, 0, 2, 10, 1);
        let scrolled: Vec<gtk::ScrolledWindow> = objects(&builder, "scrolledwindow", num_panes);

        let panes = [(0, 1), (1, 0), (1, 2), (2, 1)];
        let gutters: Vec<ActionGutter> = objects(&builder, "actiongutter", (num_panes - 1) * 2);
        let diff = Rc::new_cyclic(|this| Self {
            this: this.clone(),
            base: Base::default(),
            root: builder.object("root").unwrap(),
            toolbar: actions.object("view-toolbar").unwrap(),
            num_panes,
            auto_merge,
            comparison: Rc::default(),
            syncpoints: Syncpoints::new(&buffers),
            infos: (0..num_panes).map(|_| FileInfo::default()).collect(),
            adjustments: scrolled
                .iter()
                .map(|w| (w.hadjustment(), w.vadjustment()))
                .collect(),
            msg_areas: objects(&builder, "msgarea_mgr", num_panes),
            labels: objects(&builder, "filelabel", num_panes),
            open_buttons: objects(&builder, "file_open_button", num_panes),
            save_buttons: objects(&builder, "file_save_button", num_panes),
            readonly_toggles: objects(&builder, "readonlytoggle", num_panes),
            status_bars: objects(&builder, "statusbar", num_panes),
            chunk_maps: objects(&builder, "chunkmap", num_panes),
            link_maps: objects(&builder, "linkmap", num_panes - 1),
            gutters: gutters
                .into_iter()
                .zip(panes)
                .map(|(g, (from, to))| (g, from, to))
                .collect(),
            open_actions: vec![Cell::new(0); num_panes],
            views,
            buffers,
            find_bar,
            undo: RefCell::new(UndoSequence::new(num_panes)),
            text_filters: RefCell::default(),
            meta: RefCell::default(),
            middle_saved: Cell::default(),
            cursor: Cell::default(),
            focus: Cell::default(),
            modifiers: Cell::default(),
            live: Cell::new(true),
            replaying: Cell::default(),
            first_compare: Cell::default(),
            edits: Cell::default(),
            hscroll_lock: Cell::default(),
            vscroll_lock: Cell::default(),
            force_highlight: Cell::default(),
            force_load: Cell::default(),
        });
        diff.setup_actions();
        diff.setup_overview(&builder);
        diff.setup_panes();
        diff.load_text_filters();
        diff.update_undo_actions();
        diff.update_editing_actions();
        diff.on_chunk_changed();
        diff.recompute_label();
        diff
    }

    fn setup_actions(self: &Rc<Self>) {
        let actions: [(&str, fn(&Rc<Self>)); 48] = [
            ("add-sync-point", |d| d.edit_syncpoint(Syncpoints::add)),
            ("move-sync-point", |d| {
                d.edit_syncpoint(Syncpoints::move_to_cursor)
            }),
            // 表示名だけが add-sync-point と異なる
            ("match-sync-point", |d| d.edit_syncpoint(Syncpoints::add)),
            ("remove-sync-point", |d| {
                d.edit_syncpoint(Syncpoints::remove)
            }),
            ("clear-sync-point", |d| {
                d.edit_syncpoint(|points, _| points.clear())
            }),
            ("copy", |d| d.with_view(|view| view.emit_copy_clipboard())),
            ("cut", |d| d.with_view(|view| view.emit_cut_clipboard())),
            ("paste", |d| d.with_view(|view| view.emit_paste_clipboard())),
            ("copy-full-path", |d| {
                if let Some(file) = d.focused_file() {
                    d.root.clipboard().set_text(&files::path_or_uri(&file));
                }
            }),
            ("open-folder", |d| {
                if let Some(file) = d.focused_file() {
                    files::open_parent(&file, &d.root);
                }
            }),
            ("open-external", |d| {
                if let Some(file) = d.focus.get().and_then(|pane| d.infos[pane].file()) {
                    files::open_external(&file, d.cursor.get().line + 1, &d.root);
                }
            }),
            ("file-previous-conflict", |d| {
                d.go_to_chunk(d.cursor.get().prev_conflict, false)
            }),
            ("file-next-conflict", |d| {
                d.go_to_chunk(d.cursor.get().next_conflict, false)
            }),
            ("previous-change", |d| d.next_diff(false, false)),
            ("previous-change-shortcut", |d| d.next_diff(false, false)),
            ("next-change", |d| d.next_diff(true, false)),
            ("next-change-shortcut", |d| d.next_diff(true, false)),
            ("previous-pane", |d| d.move_pane(d.num_panes - 1)),
            ("next-pane", |d| d.move_pane(1)),
            ("file-push-left", |d| d.push_change(LEFT)),
            ("file-push-right", |d| d.push_change(RIGHT)),
            ("file-pull-left", |d| d.pull_change(LEFT)),
            ("file-pull-right", |d| d.pull_change(RIGHT)),
            ("file-copy-left-up", |d| d.copy_change(LEFT, true)),
            ("file-copy-right-up", |d| d.copy_change(RIGHT, true)),
            ("file-copy-left-down", |d| d.copy_change(LEFT, false)),
            ("file-copy-right-down", |d| d.copy_change(RIGHT, false)),
            ("file-delete", |d| {
                let Some((pane, index)) = d.pane().zip(d.comparison.current_chunk.get()) else {
                    return;
                };
                let chunk = d.differ().get_chunk(index, pane, None);
                if let Some(chunk) = chunk {
                    d.delete_chunk(pane, chunk);
                }
            }),
            ("merge-all-left", |d| d.pull_all(LEFT)),
            ("merge-all-right", |d| d.pull_all(RIGHT)),
            ("merge-all", |d| {
                let merged = d.with_raw_texts(|texts| merge_3_files(&d.differ(), texts, false).0);
                d.replace_text(0, 1, &merged);
            }),
            ("find", |d| d.start_find(false)),
            ("find-replace", |d| d.start_find(true)),
            ("find-next", |d| {
                d.find_bar.find_again(d.focus.get().unwrap_or(0), false)
            }),
            ("find-previous", |d| {
                d.find_bar.find_again(d.focus.get().unwrap_or(0), true)
            }),
            ("go-to-line", |d| {
                if let Some(pane) = d.pane() {
                    d.status_bars[pane].start_go_to_line();
                }
            }),
            ("format-as-patch", |d| crate::patch::show(d)),
            ("undo", |d| d.replay(UndoSequence::undo)),
            ("redo", |d| d.replay(UndoSequence::redo)),
            ("refresh", |d| d.refresh()),
            ("revert", |d| {
                let d = d.clone();
                glib::spawn_future_local(async move {
                    if d.confirm_discard(0..d.num_panes).await {
                        d.reload();
                    }
                });
            }),
            ("save", |d| {
                if let Some(pane) = d.pane() {
                    d.spawn_save(pane, false);
                }
            }),
            ("save-as", |d| {
                if let Some(pane) = d.pane() {
                    d.spawn_save(pane, true);
                }
            }),
            ("save-all", |d| {
                for pane in (0..d.num_panes).filter(|&pane| d.buffers[pane].is_modified()) {
                    d.spawn_save(pane, false);
                }
            }),
            ("swap-2-panes", |d| d.swap()),
            ("zoom-in", |_| style::update_font_zoom(Some(1))),
            ("zoom-out", |_| style::update_font_zoom(Some(-1))),
            ("zoom-reset", |_| style::update_font_zoom(None)),
        ];
        for (name, run) in actions {
            let this = self.this.clone();
            self.base.add_action(name, move || {
                if let Some(diff) = this.upgrade() {
                    run(&diff);
                }
            });
        }
        self.base.add_toggle("lock-scrolling", false, |_| {});
        self.base.enable("format-as-patch", self.num_panes > 1);
        self.base.enable("swap-2-panes", self.num_panes == 2);

        for name in [
            "draw-spaces-bool",
            "highlight-current-line-local",
            "show-line-numbers",
            "wrap-mode-bool",
        ] {
            let action = gio::PropertyAction::new(name, &self.views[0], name);
            self.base.actions.add_action(&action);
            for view in &self.views[1..] {
                self.views[0].bind_property(name, view, name).build();
            }
        }

        let this = self.this.clone();
        let handler = meld_settings().connect_closure(
            "text-filters-changed",
            false,
            glib::closure_local!(move |_: glib::Object| {
                if let Some(diff) = this.upgrade()
                    && diff.load_text_filters()
                {
                    diff.refresh();
                }
            }),
        );
        self.base.keep_handler(&meld_settings(), handler);
        let this = self.this.clone();
        let handler = settings().connect_changed(Some("ignore-blank-lines"), move |_, _| {
            if let Some(diff) = this.upgrade() {
                diff.refresh();
            }
        });
        self.base.keep_handler(&settings(), handler);
    }

    /// 概観マップは Grid の3行にまたがるため、Revealer も行ごとに分かれている
    fn setup_overview(&self, builder: &gtk::Builder) {
        let revealer = |name: &str| builder.object::<gtk::Revealer>(name).unwrap();
        let main = revealer("sourcemap_revealer");
        bind_view(&main, &[("show-overview-map", "reveal-child")]);
        for name in ["toolbar_sourcemap_revealer", "statusbar_sourcemap_revealer"] {
            main.bind_property("reveal-child", &revealer(name), "reveal-child")
                .sync_create()
                .build();
        }
        let action = gio::PropertyAction::new("show-overview-map", &main, "reveal-child");
        self.base.actions.add_action(&action);

        let bind_style = |object: glib::Object, property: &str, matches: fn(&str) -> bool| {
            settings()
                .bind("overview-map-style", &object, property)
                .mapping(move |value, _| value.str().map(|style| matches(style).to_value()))
                .flags(gio::SettingsBindFlags::GET)
                .build();
        };
        let object = |name: &str| builder.object::<glib::Object>(name).unwrap();
        bind_style(object("chunkmap_hbox"), "visible", |style| {
            style == "chunkmap"
        });
        bind_style(object("sourcemap_hbox"), "visible", |style| {
            style.ends_with("sourcemap")
        });
        for name in ["sourcemap0", "sourcemap1", "sourcemap2"] {
            bind_style(object(name), "compact-view", |style| {
                style == "compact-sourcemap"
            });
        }
    }

    fn setup_panes(self: &Rc<Self>) {
        let diff = self;
        for view in &self.views[1..] {
            view.bind_property("overwrite", &self.views[0], "overwrite")
                .bidirectional()
                .build();
        }
        for (i, map) in self.link_maps.iter().enumerate() {
            let side = |pane: usize| (&self.views[pane], self.pane_chunks(pane));
            map.associate(side(i), side(i + 1));
            let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
            scroll.connect_scroll(glib::clone!(
                #[weak]
                diff,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _, dy| {
                    diff.next_diff(dy > 0.0, true);
                    glib::Propagation::Stop
                }
            ));
            map.add_controller(scroll);
        }
        for (gutter, from, to) in &self.gutters {
            let (from, to) = (*from, *to);
            gutter.setup(
                self.comparison.clone(),
                from,
                glib::clone!(
                    #[weak]
                    diff,
                    move |action, chunk| {
                        // 比較が完了するまでは、以前の内容に対する変更が表示されている
                        if !diff.live.get() {
                            return;
                        }
                        match action {
                            ChunkAction::Replace => diff.replace_chunk(from, to, chunk),
                            ChunkAction::Delete => diff.delete_chunk(from, chunk),
                            ChunkAction::CopyUp => diff.copy_chunk(from, to, chunk, true),
                            ChunkAction::CopyDown => diff.copy_chunk(from, to, chunk, false),
                        }
                    }
                ),
            );
        }
        for pane in 0..self.num_panes {
            self.setup_view(pane);
            self.setup_buffer(pane);
            self.setup_bars(pane);
        }
    }

    fn setup_view(self: &Rc<Self>, pane: usize) {
        let diff = self;
        let view = &self.views[pane];
        view.set_chunks(self.pane_chunks(pane));
        view.set_syncpoints(self.syncpoints.marks(pane));
        view.set_line_renderer(LineRenderer::new(self.pane_chunks(pane)).upcast());
        view.connect_popup(glib::clone!(
            #[weak]
            diff,
            move || {
                let current = (diff.num_panes > 1).then(|| diff.syncpoints.action(pane));
                for (name, action) in [
                    ("add-sync-point", SyncAction::Add),
                    ("move-sync-point", SyncAction::Move),
                    ("match-sync-point", SyncAction::Match),
                    ("remove-sync-point", SyncAction::Remove),
                ] {
                    diff.base.enable(name, current == Some(action));
                }
            }
        ));

        let focus = gtk::EventControllerFocus::new();
        focus.connect_enter(glib::clone!(
            #[weak]
            diff,
            move |_| diff.set_focus(pane)
        ));
        focus.connect_leave(glib::clone!(
            #[weak]
            diff,
            move |_| {
                diff.modifiers.take();
                diff.update_action_mode();
                diff.update_save_actions();
            }
        ));
        view.add_controller(focus);

        let keys = gtk::EventControllerKey::new();
        // 修飾キーの状態はキーの押下前の値が届くことがあるため、キー自体を判定する
        let set_modifier = |diff: &Self, key, pressed| {
            let mut modifiers = diff.modifiers.get();
            match key {
                gdk::Key::Shift_L | gdk::Key::Shift_R => modifiers.shift = pressed,
                gdk::Key::Control_L | gdk::Key::Control_R => modifiers.control = pressed,
                _ => return,
            }
            diff.modifiers.set(modifiers);
            diff.update_action_mode();
        };
        keys.connect_key_pressed(glib::clone!(
            #[weak]
            diff,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, _| {
                set_modifier(&diff, key, true);
                if key == gdk::Key::Escape {
                    diff.find_bar.hide();
                }
                glib::Propagation::Proceed
            }
        ));
        keys.connect_key_released(glib::clone!(
            #[weak]
            diff,
            move |_, key, _, _| set_modifier(&diff, key, false)
        ));
        view.add_controller(keys);

        for widget in [
            view.upcast_ref::<gtk::Widget>(),
            self.labels[pane].upcast_ref(),
        ] {
            let target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
            target.connect_drop(glib::clone!(
                #[weak]
                diff,
                #[upgrade_or]
                false,
                move |_, value, _, _| {
                    let Ok(list) = value.get::<gdk::FileList>() else {
                        return false;
                    };
                    diff.drop_files(pane, list.files());
                    true
                }
            ));
            widget.add_controller(target);
        }

        let (horizontal, vertical) = &self.adjustments[pane];
        horizontal.connect_value_changed(glib::clone!(
            #[weak]
            diff,
            move |adjustment| diff.sync_hscroll(adjustment.value())
        ));
        vertical.connect_value_changed(glib::clone!(
            #[weak]
            diff,
            move |_| diff.sync_vscroll(pane)
        ));
    }

    fn setup_buffer(self: &Rc<Self>, pane: usize) {
        let diff = self;
        let buffer = &self.buffers[pane];
        bind_view(buffer, &[("highlight-syntax", "highlight-syntax")]);
        buffer.set_edit_hook(glib::clone!(
            #[weak]
            diff,
            move |_, edit| diff.on_edit(pane, edit)
        ));
        buffer.set_action_hook(glib::clone!(
            #[weak]
            diff,
            move |_, begin| {
                let open = &diff.open_actions[pane];
                open.set(open.get() + if begin { 1 } else { -1 });
                if !diff.live.get() {
                    return;
                }
                if begin {
                    diff.undo.borrow_mut().begin_group();
                } else {
                    let changes = diff.undo.borrow_mut().end_group();
                    diff.apply_checkpoints(changes);
                    diff.update_undo_actions();
                }
            }
        ));
        buffer.connect_has_selection_notify(glib::clone!(
            #[weak]
            diff,
            move |_| diff.update_editing_actions()
        ));
        buffer.connect_cursor_position_notify(glib::clone!(
            #[weak]
            diff,
            move |buffer| {
                let iter = buffer.iter_at_offset(buffer.cursor_position());
                let column = ViewExt::visual_column(&diff.views[pane], &iter);
                diff.status_bars[pane].set_position(iter.line() as usize, column as usize);
                if diff.focus.get() == Some(pane) {
                    diff.on_cursor_moved(false);
                }
            }
        ));
        buffer.connect_language_notify(glib::clone!(
            #[weak]
            diff,
            move |buffer| diff.status_bars[pane].set_language(buffer.language().as_ref())
        ));
    }

    fn setup_bars(self: &Rc<Self>, pane: usize) {
        let diff = self;
        let bar = &self.status_bars[pane];
        bar.set_position(0, 0);
        bar.set_encoding(&gsv::Encoding::utf8());
        bar.connect_language_changed(glib::clone!(
            #[weak]
            diff,
            move |language| diff.buffers[pane].set_language(language)
        ));
        bar.connect_encoding_changed(glib::clone!(
            #[weak]
            diff,
            move |encoding| {
                if let Some(file) = diff.infos[pane].file() {
                    diff.replace_file(pane, file, Some(encoding.clone()));
                }
            }
        ));
        bar.connect_go_to_line(glib::clone!(
            #[weak]
            diff,
            move |line| {
                let cursor = diff.cursor.get();
                if (cursor.pane, cursor.line) != (pane, line) {
                    diff.move_cursor(pane, line, false);
                }
            }
        ));
        self.open_buttons[pane].connect_selected(glib::clone!(
            #[weak]
            diff,
            move |file| diff.replace_file(pane, file, None)
        ));
        self.save_buttons[pane].connect_clicked(glib::clone!(
            #[weak]
            diff,
            move |_| diff.spawn_save(pane, false)
        ));
        self.readonly_toggles[pane].connect_toggled(glib::clone!(
            #[weak]
            diff,
            move |button| diff.set_editable(pane, !button.is_active())
        ));
    }

    fn pane_chunks(&self, pane: usize) -> PaneChunks {
        PaneChunks {
            comparison: self.comparison.clone(),
            pane,
        }
    }

    fn differ(&self) -> std::cell::Ref<'_, Differ> {
        self.comparison.differ.borrow()
    }

    fn update_differ(&self, update: impl FnOnce(&mut Differ, &[&dyn LineSource]) -> ChunkChanges) {
        let filtered: Vec<FilteredLines> =
            self.buffers.iter().cloned().map(FilteredLines).collect();
        let texts: Vec<&dyn LineSource> = filtered.iter().map(|text| text as _).collect();
        let changes = update(&mut self.comparison.differ.borrow_mut(), &texts);
        self.on_diffs_changed(changes);
    }

    fn focused_file(&self) -> Option<gio::File> {
        self.infos[self.pane()?].file()
    }

    fn with_view(&self, run: impl FnOnce(&MeldSourceView)) {
        if let Some(pane) = self.pane() {
            run(&self.views[pane]);
        }
    }

    /// 操作の対象とするペイン。メニューの操作では、表示前のペインとする
    fn pane(&self) -> Option<usize> {
        let focused = self.views.iter().position(|view| view.is_focus());
        let is_menu = |widget: gtk::Widget| {
            widget.is::<gtk::PopoverMenu>()
                || widget.ancestor(gtk::PopoverMenu::static_type()).is_some()
        };
        let focus = self.root.root().and_then(|root| root.focus());
        focused.or(self.focus.get().filter(|_| focus.is_none_or(is_menu)))
    }

    fn update_action_mode(&self) {
        let mode = match self.modifiers.get() {
            Modifiers { shift: true, .. } => ActionMode::Delete,
            Modifiers { control: true, .. } => ActionMode::Insert,
            _ => ActionMode::Replace,
        };
        for (gutter, ..) in &self.gutters {
            gutter.set_mode(mode);
        }
    }

    fn queue_draw(&self) {
        for view in &self.views {
            view.queue_draw();
            if let Some(renderer) = view.line_renderer() {
                renderer.queue_draw();
            }
        }
        self.queue_draw_links();
    }

    fn queue_draw_links(&self) {
        self.link_maps.iter().for_each(|map| map.queue_draw());
        self.gutters
            .iter()
            .for_each(|(gutter, ..)| gutter.queue_draw());
    }
}

/// カーソルの移動と操作の可否
impl FileDiff {
    fn set_focus(&self, pane: usize) {
        self.focus.set(Some(pane));
        self.find_bar.set_pane(pane);
        self.on_cursor_moved(true);
        self.on_chunk_changed();
        self.update_save_actions();
        self.update_merge_actions();
    }

    fn on_cursor_moved(&self, force: bool) {
        let Some(pane) = self.focus.get() else { return };
        let buffer = &self.buffers[pane];
        let offset = buffer.cursor_position();
        let mut cursor = self.cursor.get();
        if !force && cursor.pane == pane && cursor.offset == offset {
            return;
        }
        let line = buffer.iter_at_offset(offset).line() as usize;
        let same_line = cursor.pane == pane && cursor.line == line;
        cursor = Cursor {
            pane,
            offset,
            line,
            ..cursor
        };
        self.cursor.set(cursor);
        if same_line && !force {
            return;
        }

        let location = self.differ().locate_chunk(pane, line);
        cursor.prev = location.prev;
        cursor.next = location.next;
        {
            let differ = self.differ();
            let conflicts = || differ.conflicts.iter().copied();
            cursor.prev_conflict = location
                .prev
                .and_then(|prev| conflicts().rfind(|&conflict| conflict <= prev));
            cursor.next_conflict = location
                .next
                .and_then(|next| conflicts().find(|&conflict| conflict >= next));
        }
        self.cursor.set(cursor);
        self.base.enable("previous-change", cursor.prev.is_some());
        self.base.enable("next-change", cursor.next.is_some());
        self.base
            .enable("file-previous-conflict", cursor.prev_conflict.is_some());
        self.base
            .enable("file-next-conflict", cursor.next_conflict.is_some());
        if self.comparison.current_chunk.replace(location.current) != location.current || force {
            self.on_chunk_changed();
        }
    }

    /// カーソルのある変更に対して実行できる操作を更新する
    fn on_chunk_changed(&self) {
        let pane = self.focus.get();
        let editable = |pane: usize| self.views[pane].is_editable();
        let (mut push, mut pull, mut copy) = ([false; 2], [false; 2], [false; 2]);
        let mut delete = false;
        if let Some((pane, index)) = pane.zip(self.comparison.current_chunk.get()) {
            let neighbours = [
                pane.checked_sub(1),
                Some(pane + 1).filter(|&p| p < self.num_panes),
            ];
            for (side, neighbour) in neighbours.into_iter().enumerate() {
                let Some(neighbour) = neighbour else { continue };
                let chunk = self.differ().get_chunk(index, pane, Some(neighbour));
                let here = chunk.is_some_and(|c| c.start_a != c.end_a);
                let there = chunk.is_some_and(|c| c.start_b != c.end_b);
                push[side] = editable(neighbour) && chunk.is_some();
                pull[side] = editable(pane) && there;
                copy[side] = editable(neighbour) && here && there;
                delete |= editable(pane) && here;
            }
            // 2ペインでは、フォーカスのあるペインによらず指定した方向へ適用する
            if self.num_panes == 2 {
                push = [editable(0), editable(1)];
            }
        }
        for (side, name) in ["left", "right"].into_iter().enumerate() {
            self.base.enable(&format!("file-push-{name}"), push[side]);
            self.base.enable(&format!("file-pull-{name}"), pull[side]);
            self.base
                .enable(&format!("file-copy-{name}-up"), copy[side]);
            self.base
                .enable(&format!("file-copy-{name}-down"), copy[side]);
        }
        self.base.enable("file-delete", delete);
        self.base
            .enable("previous-pane", pane.is_some_and(|pane| pane > 0));
        self.base.enable(
            "next-pane",
            pane.is_some_and(|pane| pane + 1 < self.num_panes),
        );
        self.base.enable("open-external", pane.is_some());
        self.update_editing_actions();
        self.queue_draw();
    }

    fn update_editing_actions(&self) {
        let focus = self.focus.get();
        let selected = focus.is_some_and(|pane| self.buffers[pane].has_selection());
        let editable = focus.is_some_and(|pane| self.views[pane].is_editable());
        self.base.enable("cut", selected && editable);
        self.base.enable("copy", selected);
        self.base.enable("paste", editable);
    }

    fn update_save_actions(&self) {
        let modified = |pane: usize| self.buffers[pane].is_modified();
        self.base.enable("save", self.pane().is_some_and(modified));
        self.base
            .enable("save-all", (0..self.num_panes).any(modified));
    }

    fn update_merge_actions(&self) {
        let focused = self
            .focus
            .get()
            .filter(|&pane| self.views[pane].is_editable());
        let (left, right) = focused.map_or((false, false), |pane| {
            self.differ().has_mergeable_changes(pane)
        });
        self.base.enable("merge-all-left", left);
        self.base.enable("merge-all-right", right);
        let all = self.num_panes == 3 && self.views[1].is_editable() && {
            let (left, right) = self.differ().has_mergeable_changes(1);
            left || right
        };
        self.base.enable("merge-all", all);
    }

    fn update_undo_actions(&self) {
        self.base.enable("undo", self.undo.borrow().can_undo());
        self.base.enable("redo", self.undo.borrow().can_redo());
    }

    fn go_to_chunk(&self, target: Option<usize>, centered: bool) {
        let pane = self.pane().unwrap_or(usize::from(self.num_panes > 1));
        let chunk = target.and_then(|index| self.differ().get_chunk(index, pane, None));
        let (Some(index), Some(chunk)) = (target, chunk) else {
            self.root.error_bell();
            return;
        };
        let buffer = &self.buffers[pane];
        if buffer.iter_at_offset(buffer.cursor_position()).line() as usize != chunk.start_a {
            buffer.place_cursor(&buffer.iter_at_line_or_eof(chunk.start_a));
        }

        let tolerance = if centered { 0.0 } else { 0.2 };
        let starts = self.differ().chunk_starts(index);
        for (pane, start) in starts.into_iter().enumerate().take(self.num_panes) {
            if let Some(start) = start {
                let mut iter = self.buffers[pane].iter_at_line_or_eof(start);
                self.views[pane].scroll_to_iter(&mut iter, tolerance, true, 0.5, 0.5);
            }
        }
        let view = &self.views[pane];
        view.scroll_to_mark(&buffer.get_insert(), tolerance, true, 0.5, 0.5);
        view.add_fade(
            &buffer.iter_at_line_or_eof(chunk.start_a),
            &buffer.iter_at_line_or_eof(chunk.end_a),
            style::theme().focus_highlight.with_alpha(0.3),
            true,
            400_000,
        );
    }

    /// use_viewport の指定時は、カーソルではなく表示中の位置を基準とする
    fn next_diff(&self, down: bool, use_viewport: bool) {
        let cursor = self.cursor.get();
        let mut target = if down { cursor.next } else { cursor.prev };
        if use_viewport {
            let view = &self.views[cursor.pane];
            let area = view.visible_rect();
            let chunk = target.and_then(|index| self.differ().get_chunk(index, cursor.pane, None));
            // 対象が既に表示されている場合は、末尾付近で同じ変更に留まることを防ぐ
            let visible = chunk.is_some_and(|chunk| {
                let y = crate::widgets::y_for_line(view, chunk.start_a);
                (area.y()..=area.y() + area.height()).contains(&y)
            });
            if !visible {
                let middle = crate::widgets::line_for_y(view, area.y() + area.height() / 2);
                let location = self.differ().locate_chunk(cursor.pane, middle);
                target = if down { location.next } else { location.prev };
            }
        }
        self.go_to_chunk(target, false);
    }

    fn move_cursor(&self, pane: usize, line: usize, focus: bool) {
        let (buffer, view) = (&self.buffers[pane], &self.views[pane]);
        if focus {
            view.grab_focus();
        }
        buffer.place_cursor(&buffer.iter_at_line_or_eof(line));
        view.scroll_to_mark(&buffer.get_insert(), 0.1, true, 0.5, 0.5);
    }

    /// offset だけ右のペインの対応する行へカーソルを移動する
    fn move_pane(&self, offset: usize) {
        let pane = self.pane().unwrap_or(self.num_panes - 1);
        let new_pane = (pane + offset) % self.num_panes;
        let line = self.corresponding_line(
            self.comparison.current_chunk.get(),
            self.cursor.get().line,
            pane,
            new_pane,
        );
        self.move_cursor(new_pane, line, true);
    }

    /// 指定行を含む変更、または変更の間の一致範囲を返す
    fn enclosing_chunk(
        &self,
        index: Option<usize>,
        line: usize,
        pane: usize,
        other: usize,
    ) -> DiffChunk {
        let differ = self.differ();
        if let Some(chunk) = index.and_then(|index| differ.get_chunk(index, pane, Some(other))) {
            return chunk;
        }
        let location = differ.locate_chunk(pane, line);
        let get = |index| differ.get_chunk(index, pane, Some(other));
        let prev = location
            .prev
            .and_then(|prev| (0..=prev).rev().find_map(get));
        let next = location
            .next
            .and_then(|next| (next..differ.diff_count()).find_map(get));
        let count = |pane: usize| self.buffers[pane].line_count() as usize;
        DiffChunk::new(
            Tag::Equal,
            prev.map_or(0, |chunk| chunk.end_a),
            next.map_or(count(pane) - 1, |chunk| chunk.start_a),
            prev.map_or(0, |chunk| chunk.end_b),
            next.map_or(count(other) - 1, |chunk| chunk.start_b),
        )
    }

    fn corresponding_line(
        &self,
        index: Option<usize>,
        line: usize,
        pane: usize,
        new_pane: usize,
    ) -> usize {
        if pane.abs_diff(new_pane) == 2 {
            let middle = self.corresponding_line(index, line, pane, 1);
            return self.corresponding_line(index, middle, 1, new_pane);
        }
        let chunk = self.enclosing_chunk(index, line, pane, new_pane);

        // 移動先のカーソルが既に対応する範囲にある場合は、編集中とみなして維持する
        let buffer = &self.buffers[new_pane];
        let current = buffer.iter_at_offset(buffer.cursor_position()).line() as usize;
        let current_index = self.differ().locate_chunk(new_pane, current).current;
        let same = if current_index.is_some() {
            current_index == index
        } else {
            let other = self.enclosing_chunk(None, current, new_pane, pane);
            (other.start_a, other.end_a) == (chunk.start_b, chunk.end_b)
        };
        if same {
            return current;
        }
        let height = chunk.end_a.saturating_sub(chunk.start_a);
        let new_height = chunk.end_b.saturating_sub(chunk.start_b);
        let offset = line.saturating_sub(chunk.start_a);
        chunk.start_b + (offset * new_height).checked_div(height).unwrap_or(0)
    }

    fn start_find(&self, replace: bool) {
        let pane = self.focus.get().unwrap_or(0);
        let buffer = &self.buffers[pane];
        let selected = buffer
            .selection_bounds()
            .filter(|_| self.pane().is_some())
            .map(|(start, end)| buffer.text(&start, &end, false));
        self.find_bar.start(pane, replace, selected.as_deref());
    }
}

/// 変更の適用と編集履歴
impl FileDiff {
    /// カーソルのある変更を direction 側のペインとの組で返す。値は (元, 先, 変更)
    fn action_chunk(&self, direction: isize, pull: bool) -> Option<(usize, usize, DiffChunk)> {
        let pane = self.focus.get()?;
        let other = pane
            .checked_add_signed(direction)
            .filter(|&p| p < self.num_panes)?;
        let (from, to) = if pull { (other, pane) } else { (pane, other) };
        let index = self.comparison.current_chunk.get()?;
        let chunk = self.differ().get_chunk(index, from, Some(to))?;
        Some((from, to, chunk))
    }

    fn push_change(&self, direction: isize) {
        if self.num_panes == 2 {
            let (from, to) = if direction == LEFT { (1, 0) } else { (0, 1) };
            let index = self.comparison.current_chunk.get();
            let chunk = index.and_then(|index| self.differ().get_chunk(index, from, Some(to)));
            if let Some(chunk) = chunk {
                self.replace_chunk(from, to, chunk);
            }
        } else if let Some((from, to, chunk)) = self.action_chunk(direction, false) {
            self.replace_chunk(from, to, chunk);
        }
    }

    fn pull_change(&self, direction: isize) {
        if let Some((from, to, chunk)) = self.action_chunk(direction, true) {
            self.replace_chunk(from, to, chunk);
        }
    }

    fn copy_change(&self, direction: isize, up: bool) {
        if let Some((from, to, chunk)) = self.action_chunk(direction, false) {
            self.copy_chunk(from, to, chunk, up);
        }
    }

    fn chunk_text(&self, pane: usize, start: usize, end: usize) -> glib::GString {
        let buffer = &self.buffers[pane];
        buffer.text(
            &buffer.iter_at_line_or_eof(start),
            &buffer.iter_at_line_or_eof(end),
            false,
        )
    }

    fn copy_chunk(&self, from: usize, to: usize, chunk: DiffChunk, up: bool) {
        let mut text = self
            .chunk_text(from, chunk.start_a, chunk.end_a)
            .to_string();
        let buffer = &self.buffers[to];
        let count = |pane: usize| self.buffers[pane].line_count() as usize;
        if up && chunk.end_a >= count(from) && chunk.start_b < count(to) {
            text.push('\n');
        }
        let line = if up { chunk.start_b } else { chunk.end_b };
        let start = buffer.create_mark(None, &buffer.iter_at_line_or_eof(line), true);
        let end = buffer.insert_at_line(line, &text);
        self.fade(to, &buffer.iter_at_mark(&start), &end, Tag::Insert);
        buffer.delete_mark(&start);
    }

    fn replace_chunk(&self, from: usize, to: usize, chunk: DiffChunk) {
        let text = self.chunk_text(from, chunk.start_a, chunk.end_a);
        let buffer = &self.buffers[to];
        let start = buffer.create_mark(None, &buffer.iter_at_line_or_eof(chunk.start_b), true);
        buffer.begin_user_action();
        buffer.delete(
            &mut buffer.iter_at_line_or_eof(chunk.start_b),
            &mut buffer.iter_at_line_or_eof(chunk.end_b),
        );
        let end = buffer.insert_at_line(chunk.start_b, &text);
        let end = buffer.create_mark(None, &end, true);
        buffer.place_cursor(&buffer.iter_at_line_or_eof(chunk.start_b));
        buffer.end_user_action();
        let tag = if chunk.start_a == chunk.end_a {
            Tag::Conflict
        } else {
            Tag::Insert
        };
        self.fade(
            to,
            &buffer.iter_at_mark(&start),
            &buffer.iter_at_mark(&end),
            tag,
        );
        buffer.delete_mark(&start);
        buffer.delete_mark(&end);
    }

    fn delete_chunk(&self, pane: usize, chunk: DiffChunk) {
        let buffer = &self.buffers[pane];
        let mut start = buffer.iter_at_line_or_eof(chunk.start_a);
        if chunk.end_a >= buffer.line_count() as usize {
            // 最終行には改行がないため、直前の行の改行を削除する
            start.backward_cursor_position();
        }
        buffer.delete(&mut start, &mut buffer.iter_at_line_or_eof(chunk.end_a));
        self.fade(pane, &start, &start, Tag::Conflict);
    }

    fn fade(&self, pane: usize, start: &gtk::TextIter, end: &gtk::TextIter, tag: Tag) {
        let color = style::theme().change(tag).fill;
        self.views[pane].add_fade(start, end, color, false, 500_000);
    }

    fn with_raw_texts<T>(&self, run: impl FnOnce(&[&dyn LineSource]) -> T) -> T {
        let raw: Vec<RawLines> = self.buffers.iter().cloned().map(RawLines).collect();
        let texts: Vec<&dyn LineSource> = raw.iter().map(|text| text as _).collect();
        run(&texts)
    }

    fn pull_all(&self, direction: isize) {
        let Some(to) = self.focus.get() else { return };
        let Some(from) = to
            .checked_add_signed(direction)
            .filter(|&p| p < self.num_panes)
        else {
            return;
        };
        let merged = self.with_raw_texts(|texts| merge_2_files(&self.differ(), texts, from, to));
        self.replace_text(from, to, &merged);
    }

    /// to の全文を置き換え、スクロール位置を from に合わせる
    fn replace_text(&self, from: usize, to: usize, text: &str) {
        self.vscroll_lock.set(true);
        self.buffers[to].begin_user_action();
        self.buffers[to].set_text(text);
        self.buffers[to].end_user_action();
        let this = self.this.clone();
        glib::MainContext::default().spawn_local_with_priority(doc::task_priority(), async move {
            if let Some(diff) = this.upgrade() {
                diff.vscroll_lock.set(false);
                diff.sync_vscroll(from);
            }
        });
    }

    fn on_edit(&self, pane: usize, edit: &BufferEdit) {
        self.edits.set(self.edits.get() + 1);
        if !self.live.get() {
            return;
        }
        if !self.replaying.get() {
            let changes = self.undo.borrow_mut().add(Edit {
                buffer: pane,
                offset: edit.offset,
                text: edit.text.to_string(),
                kind: edit.kind,
            });
            self.apply_checkpoints(changes);
            self.update_undo_actions();
        }
        // 同期点がある場合は部分的な再比較ができないため、手動での更新に任せる
        let has_syncpoints = self
            .differ()
            .syncpoints
            .iter()
            .any(|points| !points.is_empty());
        if self.num_panes > 1 && !has_syncpoints {
            self.update_differ(|differ, texts| {
                differ.change_sequence(pane, edit.start_line, edit.line_delta, texts)
            });
            self.on_cursor_moved(true);
        }
    }

    fn apply_checkpoints(&self, changes: CheckpointChanges) {
        if changes.is_empty() {
            return;
        }
        for (pane, checkpointed) in changes {
            self.buffers[pane].set_modified(!checkpointed);
        }
        self.recompute_label();
    }

    fn replay(
        &self,
        step: impl FnOnce(&mut UndoSequence) -> Option<(Vec<Edit>, CheckpointChanges)>,
    ) {
        let Some((edits, changes)) = step(&mut self.undo.borrow_mut()) else {
            return;
        };
        self.replaying.set(true);
        for edit in &edits {
            let buffer = &self.buffers[edit.buffer];
            let mut start = buffer.iter_at_offset(edit.offset as i32);
            match edit.kind {
                EditKind::Insert => buffer.insert(&mut start, &edit.text),
                EditKind::Delete => {
                    let length = edit.text.chars().count();
                    let mut end = buffer.iter_at_offset((edit.offset + length) as i32);
                    buffer.delete(&mut start, &mut end);
                }
            }
            buffer.place_cursor(&start);
        }
        self.replaying.set(false);
        self.apply_checkpoints(changes);
        self.update_undo_actions();
        for edit in &edits {
            self.views[edit.buffer].scroll_mark_onscreen(&self.buffers[edit.buffer].get_insert());
        }
    }

    fn edit_syncpoint(&self, edit: impl FnOnce(&Syncpoints, usize)) {
        let Some(pane) = self.pane().filter(|_| self.num_panes > 1) else {
            return;
        };
        edit(&self.syncpoints, pane);
        let active = !self.syncpoints.lines().is_empty();
        for area in &self.msg_areas {
            if active {
                area.show(
                    None,
                    &gettext("Live comparison updating disabled"),
                    Some(&gettext(
                        "Live updating of comparisons is disabled when synchronization points are \
                         active. You can still manually refresh the comparison, and live updates \
                         will resume when synchronization points are cleared.",
                    )),
                    &[],
                    |_| {},
                );
                area.set_id(MessageId::Syncpoints);
            } else if area.id() == Some(MessageId::Syncpoints) {
                area.clear();
            }
        }
        self.refresh();
    }
}

/// 比較の実行と結果の表示
impl FileDiff {
    /// 有効なフィルタの構成が変わった場合に true を返す
    fn load_text_filters(&self) -> bool {
        let patterns = |filters: &[FilterEntry]| -> Vec<String> {
            filters
                .iter()
                .filter(|f| f.active)
                .map(|f| f.filter_string.clone())
                .collect()
        };
        let filters = meld_settings().text_filters();
        let changed = patterns(&filters) != patterns(&self.text_filters.borrow());
        for (index, filter) in filters.iter().enumerate() {
            let name = format!("text-custom-filter-{index}");
            let this = self.this.clone();
            self.base.add_toggle(&name, filter.active, move |active| {
                let Some(diff) = this.upgrade() else { return };
                diff.text_filters.borrow_mut()[index].active = active;
                diff.apply_text_filters();
                diff.refresh();
            });
            self.base.enable(&name, filter.filter.is_some());
        }
        self.text_filters.replace(filters);
        self.apply_text_filters();
        changed
    }

    fn apply_text_filters(&self) {
        let filters = self.text_filters.borrow();
        let active: Vec<_> = filters
            .iter()
            .filter(|f| f.active)
            .filter_map(|f| f.filter.clone())
            .collect();
        for buffer in &self.buffers {
            buffer.set_filters(active.clone());
        }
    }

    fn is_loading(&self) -> bool {
        let is_loading = |info: &FileInfo| info.state.get() == LoadState::Loading;
        self.infos.iter().any(is_loading)
    }

    pub fn refresh(&self) {
        // 読み込み中の場合は、完了後に比較が実行される
        if self.is_loading() {
            return;
        }
        if self.first_compare.get() {
            // 新しい設定で比較をやり直させる
            self.edits.set(self.edits.get() + 1);
            return;
        }
        // 実行中の比較の結果は、これから開始する比較の結果より後に反映してはならない
        self.base.stop();
        self.clear_comparison();
        let (job, result) = self.start_compare();
        if let Ok(diffs) = result.recv_timeout(COMPARE_WAIT) {
            self.finish_compare(diffs);
            self.set_live(true);
            self.detect_languages();
            return;
        }
        let Some(this) = self.this.upgrade() else {
            return;
        };
        let focus = self.views.iter().position(|view| view.is_focus());
        self.set_live(false);
        let diff = this.clone();
        doc::add_task(&this, async move {
            diff.wait_compare(job, result).await;
            if diff.is_loading() {
                return;
            }
            diff.set_live(true);
            diff.detect_languages();
            if let Some(pane) = focus {
                diff.views[pane].grab_focus();
            }
        });
    }

    fn clear_comparison(&self) {
        self.comparison.differ.borrow_mut().clear();
        self.comparison.current_chunk.set(None);
        for buffer in &self.buffers {
            buffer.remove_tag_by_name("inline", &buffer.start_iter(), &buffer.end_iter());
            // 正規表現の変更に伴い、強調表示とキャッシュを再計算する
            buffer.remove_tag_by_name("dimmed", &buffer.start_iter(), &buffer.end_iter());
        }
        self.apply_text_filters();
        for area in &self.msg_areas {
            if matches!(area.id(), Some(MessageId::Same | MessageId::SlowHighlight)) {
                area.clear();
            }
        }
    }

    fn start_compare(&self) -> (gio::JoinHandle<()>, mpsc::Receiver<[Vec<DiffChunk>; 2]>) {
        let points = self.syncpoints.lines();
        let mut syncpoints: [Vec<_>; 2] = Default::default();
        for (side, other) in (0..self.num_panes).filter(|&pane| pane != 1).enumerate() {
            syncpoints[side] = points
                .iter()
                .map(|lines| (lines[1], lines[other]))
                .collect();
        }
        self.comparison.differ.borrow_mut().syncpoints = syncpoints.clone();
        let texts: Vec<_> = self
            .buffers
            .iter()
            .map(|buffer| FilteredLines(buffer.clone()).lines(0..usize::MAX))
            .collect();
        let (sender, receiver) = mpsc::channel();
        let job = gio::spawn_blocking(move || {
            // 比較が中止された場合は、受信側が存在しない
            let _ = sender.send(diff_all(&texts, &syncpoints));
        });
        (job, receiver)
    }

    async fn wait_compare(
        &self,
        mut job: gio::JoinHandle<()>,
        mut result: mpsc::Receiver<[Vec<DiffChunk>; 2]>,
    ) {
        loop {
            let edits = self.edits.get();
            job.await.unwrap();
            if edits == self.edits.get() {
                break;
            }
            (job, result) = self.start_compare();
        }
        self.finish_compare(result.recv().unwrap());
    }

    fn finish_compare(&self, diffs: [Vec<DiffChunk>; 2]) {
        self.update_differ(|differ, texts| {
            differ.ignore_blanks = settings().boolean("ignore-blank-lines");
            differ.set_diffs(diffs, texts)
        });
        self.on_cursor_moved(true);
        self.queue_draw();
    }

    fn set_live(&self, live: bool) {
        self.live.set(live);
        for (pane, view) in self.views.iter().enumerate() {
            view.set_sensitive(live);
            if live && self.auto_merge && pane != 1 {
                view.set_editable(false);
            }
        }
    }

    fn detect_languages(&self) {
        let languages: Vec<Option<gsv::Language>> = self
            .infos
            .iter()
            .map(|info| guess_language(&info.file()?))
            .collect();
        let known: Vec<&gsv::Language> = languages.iter().flatten().collect();
        // 判定できた言語が1種類だけの場合は、残りも同じ言語とみなす
        let common = known.first().filter(|_| all_same(&known)).copied();
        for (buffer, language) in self.buffers.iter().zip(&languages) {
            buffer.set_language(common.or(language.as_ref()));
        }
    }

    /// すべてのファイルを読み込んだ後の最初の比較
    async fn compare_loaded(&self) {
        self.first_compare.set(true);
        if self.auto_merge {
            let (job, result) = self.start_compare();
            job.await.unwrap();
            let filtered: Vec<FilteredLines> =
                self.buffers.iter().cloned().map(FilteredLines).collect();
            let texts: Vec<&dyn LineSource> = filtered.iter().map(|text| text as _).collect();
            let mut differ = Differ::default();
            differ.auto_merge = true;
            differ.set_diffs(result.recv().unwrap(), &texts);
            let (merged, unresolved) =
                self.with_raw_texts(|texts| merge_3_files(&differ, texts, true));
            self.comparison.differ.borrow_mut().unresolved = unresolved;
            self.buffers[1].set_text(&merged);
            self.recompute_label();
        }
        for buffer in &self.buffers {
            buffer.place_cursor(&buffer.start_iter());
        }
        let (job, result) = self.start_compare();
        self.wait_compare(job, result).await;
        self.first_compare.set(false);
        // 比較中に、別のファイルを開く操作が行われた場合
        if self.is_loading() {
            return;
        }
        self.set_live(true);
        self.detect_languages();
        self.views[usize::from(self.num_panes > 1)].grab_focus();
        self.update_merge_actions();
        let target = {
            let differ = self.differ();
            let first = || {
                let location = differ.locate_chunk(self.num_panes.min(2) - 1, 0);
                location.current.or(location.next)
            };
            differ.conflicts.first().copied().or_else(first)
        };
        let this = self.this.clone();
        glib::MainContext::default().spawn_local_with_priority(doc::task_priority(), async move {
            if let Some(diff) = this.upgrade().filter(|_| target.is_some()) {
                diff.go_to_chunk(target, true);
            }
        });
    }

    fn on_diffs_changed(&self, changes: ChunkChanges) {
        for (pane, map) in self.chunk_maps.iter().enumerate() {
            map.set_chunks(self.differ().single_changes(pane));
        }
        for (gutter, from, to) in &self.gutters {
            gutter.set_chunks(self.differ().pair_changes(*from, *to));
        }
        self.queue_draw();

        for (other, chunk) in changes.removed.iter().flat_map(replacements) {
            for (buffer, start, end) in self.chunk_bounds(other, &chunk) {
                buffer.remove_tag_by_name("inline", &start, &end);
            }
        }
        let added = changes.added.iter().map(|chunks| (chunks, false));
        let modified = changes.modified.iter().map(|chunks| (chunks, true));
        let mut highlights = Vec::new();
        let mut too_long = false;
        for (chunks, clear) in added.chain(modified) {
            for (other, chunk) in replacements(chunks) {
                let bounds = self.chunk_bounds(other, &chunk);
                let texts = bounds
                    .each_ref()
                    .map(|(b, start, end)| b.text(start, end, false));
                // 文字数は常にバイト数以下のため、数える必要があるのは超過した場合に限られる
                let length: usize = texts.iter().map(|text| text.len()).sum();
                let is_long = length > INLINE_LIMIT
                    && texts.iter().map(|text| text.chars().count()).sum::<usize>() > INLINE_LIMIT;
                if is_long && !self.force_highlight.get() {
                    for (buffer, start, end) in bounds {
                        buffer.apply_tag_by_name("inline", &start, &end);
                    }
                    too_long = true;
                    continue;
                }
                let marks = bounds.each_ref().map(|(buffer, start, end)| {
                    (
                        buffer.create_mark(None, start, true),
                        buffer.create_mark(None, end, true),
                    )
                });
                highlights.push(Highlight {
                    other,
                    chunk,
                    marks,
                    texts,
                    clear,
                });
            }
        }
        self.start_highlighting(highlights);
        if too_long {
            self.show_highlighting_prompt();
        }
        self.update_merge_actions();
        self.show_identical();
    }

    /// 中央と other のペインで変更に対応する範囲
    fn chunk_bounds(
        &self,
        other: usize,
        chunk: &DiffChunk,
    ) -> [(&MeldBuffer, gtk::TextIter, gtk::TextIter); 2] {
        let bounds = |pane: usize, start: usize, end: usize| {
            let buffer = &self.buffers[pane];
            (
                buffer,
                buffer.iter_at_line_or_eof(start),
                buffer.iter_at_line_or_eof(end),
            )
        };
        [
            bounds(1, chunk.start_a, chunk.end_a),
            bounds(other, chunk.start_b, chunk.end_b),
        ]
    }

    fn start_highlighting(&self, highlights: Vec<Highlight>) {
        if highlights.is_empty() {
            return;
        }
        let this = self.this.clone();
        let job = self.base.start_job();
        glib::spawn_future_local(async move {
            for highlight in highlights {
                let mut matches = None;
                if !job.is_cancelled() {
                    let texts = highlight
                        .texts
                        .each_ref()
                        .map(|text| text.chars().collect::<Vec<_>>());
                    matches = gio::spawn_blocking(move || inline_opcodes(&texts[0], &texts[1]))
                        .await
                        .ok();
                }
                let Some(diff) = this.upgrade() else { return };
                diff.apply_highlight(highlight, matches.filter(|_| !job.is_cancelled()));
            }
            if let Some(diff) = this.upgrade() {
                diff.base.finish_job(&job);
            }
        });
    }

    /// matches が None の場合は、比較用のマークの削除だけを行う
    fn apply_highlight(&self, highlight: Highlight, matches: Option<Vec<DiffChunk>>) {
        let Highlight {
            other,
            chunk,
            marks,
            texts,
            clear,
        } = highlight;
        let buffers = [&self.buffers[1], &self.buffers[other]];
        let bounds = [0, 1].map(|i| {
            let (start, end) = &marks[i];
            let bounds = (buffers[i].iter_at_mark(start), buffers[i].iter_at_mark(end));
            buffers[i].delete_mark(start);
            buffers[i].delete_mark(end);
            bounds
        });
        let Some(matches) = matches else { return };
        // 比較中に編集された場合は、新しい内容での比較が別に行われる
        let unchanged = (0..2).all(|i| {
            let (start, end) = &bounds[i];
            buffers[i].text(start, end, false) == texts[i]
        });
        if !unchanged || !self.differ().has_chunk(other, &chunk) {
            return;
        }
        if clear {
            for (buffer, (start, end)) in buffers.iter().zip(&bounds) {
                buffer.remove_tag_by_name("inline", start, end);
            }
        }
        let lengths = bounds.map(|(start, end)| (end.offset() - start.offset()) as usize);
        let is_visible = |m: &&DiffChunk| {
            if m.tag != Tag::Equal {
                return true;
            }
            // 短い一致は、強調表示が細切れになるため無視する
            let at_edge = (m.start_a == 0 && m.start_b == 0)
                || (m.end_a == lengths[0] && m.end_b == lengths[1]);
            !at_edge && (m.end_a - m.start_a < 3 || m.end_b - m.start_b < 3)
        };
        for m in matches.iter().filter(is_visible) {
            let ranges = [(m.start_a, m.end_a), (m.start_b, m.end_b)];
            for i in 0..2 {
                let offset = bounds[i].0.offset();
                let mut start = buffers[i].iter_at_offset(offset + ranges[i].0 as i32);
                let mut end = buffers[i].iter_at_offset(offset + ranges[i].1 as i32);
                // 結合文字だけの差異は、結合先の文字全体を強調する
                if !start.is_cursor_position() {
                    start.backward_cursor_position();
                }
                if !end.is_cursor_position() {
                    end.forward_cursor_position();
                }
                buffers[i].apply_tag_by_name("inline", &start, &end);
            }
        }
    }

    /// いずれかのボタンを押すと、すべてのペインのメッセージを消去する
    fn show_message(
        &self,
        pane: usize,
        icon: Option<&str>,
        primary: &str,
        secondary: Option<&str>,
        buttons: &[(&str, gtk::ResponseType)],
        run: impl Fn(&Self) + 'static,
    ) {
        let this = self.this.clone();
        self.msg_areas[pane].show(icon, primary, secondary, buttons, move |response| {
            let Some(diff) = this.upgrade() else { return };
            diff.msg_areas.iter().for_each(MsgArea::clear);
            if response == gtk::ResponseType::Ok {
                run(&diff);
            }
        });
    }

    fn show_highlighting_prompt(&self) {
        for (pane, area) in self.msg_areas.iter().enumerate() {
            // 同じアクセスキーは、最初のペインだけに割り当てる
            let keep = if pane == 0 {
                gettext("_Keep highlighting")
            } else {
                gettext("Keep highlighting")
            };
            self.show_message(
                pane,
                None,
                &gettext("Change highlighting incomplete"),
                Some(&gettext(
                    "Some changes were not highlighted because they were too large. You can force \
                     Meld to take longer to highlight larger changes, though this may be slow.",
                )),
                &[
                    (&gettext("Hi_de"), gtk::ResponseType::Close),
                    (&keep, gtk::ResponseType::Ok),
                ],
                |diff| {
                    diff.force_highlight.set(true);
                    diff.refresh();
                },
            );
            area.set_id(MessageId::SlowHighlight);
        }
    }

    fn show_identical(&self) {
        let ids: Vec<_> = self.infos.iter().map(FileInfo::file_id).collect();
        let duplicate = (1..ids.len()).find(|&i| ids[i].is_some() && ids[..i].contains(&ids[i]));
        if let Some(pane) = duplicate {
            let primary = gettext("File {} is being compared to itself")
                .replace("{}", &self.infos[pane].label());
            for pane in 0..self.num_panes {
                self.show_message(
                    pane,
                    Some("dialog-warning-symbolic"),
                    &primary,
                    None,
                    &[(&gettext("Hi_de"), gtk::ResponseType::Close)],
                    |_| {},
                );
            }
            return;
        }
        if !self.differ().sequences_identical() {
            for area in &self.msg_areas {
                if area.id() == Some(MessageId::Same) {
                    area.clear();
                }
            }
            return;
        }
        if self.num_panes == 1 || self.msg_areas.iter().any(MsgArea::has_message) {
            return;
        }

        let mut primary = gettext("Files are identical");
        let mut secondary = None;
        let mut action = None;
        let newlines: Vec<_> = self
            .infos
            .iter()
            .map(|info| info.source.borrow().newline_type())
            .collect();
        if self
            .text_filters
            .borrow()
            .iter()
            .any(|filter| filter.active)
        {
            secondary = Some(gettext(
                "Text filters are being used, and may be masking differences between files. Would \
                 you like to compare the unfiltered files?",
            ));
            action = Some(gettext("Show without filters"));
        } else if !all_same(&newlines) {
            primary = gettext("Files differ in line endings only");
            let lines: Vec<String> = self
                .infos
                .iter()
                .zip(&newlines)
                .map(|(info, newline)| {
                    let name = match newline {
                        gsv::NewlineType::CrLf => gettext("DOS/Windows (CR-LF)"),
                        gsv::NewlineType::Cr => gettext("Mac OS (CR)"),
                        _ => gettext("UNIX (LF)"),
                    };
                    format!("\t{}: {name}", info.label())
                })
                .collect();
            secondary = Some(
                gettext("Files are identical except for differing line endings:\n%s")
                    .replace("%s", &lines.join("\n")),
            );
        }
        for (pane, area) in self.msg_areas.iter().enumerate() {
            let hide = gettext(if pane == 0 { "Hi_de" } else { "Hide" });
            let mut buttons = vec![(&*hide, gtk::ResponseType::Close)];
            buttons.extend(action.as_deref().map(|a| (a, gtk::ResponseType::Ok)));
            self.show_message(
                pane,
                None,
                &primary,
                secondary.as_deref(),
                &buttons,
                |diff| {
                    for (index, filter) in diff.text_filters.borrow_mut().iter_mut().enumerate() {
                        filter.active = false;
                        diff.base
                            .set_toggle(&format!("text-custom-filter-{index}"), false);
                    }
                    diff.refresh();
                },
            );
            area.set_id(MessageId::Same);
        }
    }

    fn sync_hscroll(&self, value: f64) {
        if self.hscroll_lock.get() || self.base.action_state("lock-scrolling") {
            return;
        }
        self.hscroll_lock.set(true);
        for (adjustment, _) in &self.adjustments {
            adjustment.set_value(value);
        }
        self.hscroll_lock.set(false);
    }

    /// 対応する行が各ペインの同じ高さに表示されるようにスクロールする
    fn sync_vscroll(&self, mut master: usize) {
        if self.vscroll_lock.get() {
            return;
        }
        self.queue_draw_links();
        if self.base.action_state("lock-scrolling") {
            return;
        }
        self.vscroll_lock.set(true);
        let adjustment = &self.adjustments[master].1;
        let syncpoint = calc_syncpoint(
            adjustment.value(),
            adjustment.lower(),
            adjustment.upper(),
            adjustment.page_size(),
        );
        let sync_y = adjustment.value() + adjustment.page_size() * syncpoint;
        let view = &self.views[master];
        let (iter, _) = view.line_at_y(sync_y as i32);
        let (line_y, height) = view.line_yrange(&iter);
        // 折り返した行の途中にも合わせられるように、小数で計算する
        let mut target =
            f64::from(iter.line()) + (sync_y - f64::from(line_y)) / f64::from(height.max(1));

        // 3ペインの左右は、中央を経由して連動させる
        let influence: [&[usize]; 3] = [&[1, 2], &[0, 2], &[1, 0]];
        for &pane in influence[master]
            .iter()
            .filter(|&&pane| pane < self.num_panes)
        {
            let other_line = self.map_line(master, pane, target);
            let (view, adjustment) = (&self.views[pane], &self.adjustments[pane].1);
            let iter = self.buffers[pane].iter_at_line_or_eof(other_line as usize);
            let (y, height) = view.line_yrange(&iter);
            let factor = if iter.is_end() {
                1.0
            } else {
                other_line.fract()
            };
            let mut value = f64::from(y) + factor * f64::from(height);
            if syncpoint > 0.5 {
                value += f64::from(view.bottom_margin()) * (syncpoint - 0.5) / 0.5;
            }
            value -= adjustment.page_size() * syncpoint;
            let max = adjustment.upper() - adjustment.page_size();
            adjustment.set_value(value.min(max).max(adjustment.lower()).floor());
            if pane == 1 {
                (master, target) = (1, other_line);
            }
        }
        self.vscroll_lock.set(false);
        self.queue_draw_links();
    }

    /// 行の位置を、対応する変更または一致範囲の中での比率を保って別のペインへ変換する
    fn map_line(&self, from: usize, to: usize, line: f64) -> f64 {
        let count = |pane: usize| self.buffers[pane].line_count() as usize;
        let (mut start_a, mut end_a) = (0, count(from));
        let (mut start_b, mut end_b) = (0, count(to));
        for chunk in self.differ().pair_changes(from, to) {
            if chunk.start_a as f64 >= line {
                (end_a, end_b) = (chunk.start_a, chunk.start_b);
                break;
            }
            if chunk.end_a as f64 >= line {
                (start_a, end_a) = (chunk.start_a, chunk.end_a);
                (start_b, end_b) = (chunk.start_b, chunk.end_b);
                break;
            }
            (start_a, start_b) = (chunk.end_a, chunk.end_b);
        }
        let length = end_a.saturating_sub(start_a).max(1) as f64;
        let fraction = (line - start_a as f64) / length;
        start_b as f64 + fraction * (end_b as f64 - start_b as f64)
    }
}

fn replacements(chunks: &MergedChunk) -> impl Iterator<Item = (usize, DiffChunk)> + use<> {
    let sides = [
        chunks.0.map(|chunk| (0, chunk)),
        chunks.1.map(|chunk| (2, chunk)),
    ];
    sides
        .into_iter()
        .flatten()
        .filter(|(_, chunk)| chunk.tag == Tag::Replace)
}

/// ファイルの読み込みと保存
impl FileDiff {
    pub fn set_files(&self, files: Vec<Option<gio::File>>, encodings: Vec<Option<gsv::Encoding>>) {
        let encodings = encodings.into_iter().chain(std::iter::repeat(None));
        let mut loads = Vec::new();
        for (pane, (file, encoding)) in files.into_iter().zip(encodings).enumerate() {
            match file {
                Some(file) => loads.push((pane, file, encoding)),
                None => self.infos[pane].state.set(LoadState::Finished),
            }
        }
        self.load(loads);
    }

    fn load(&self, loads: Vec<(usize, gio::File, Option<gsv::Encoding>)>) {
        let Some(this) = self.this.upgrade() else {
            return;
        };
        self.set_live(false);
        self.clear_comparison();
        self.undo.borrow_mut().clear();
        self.update_undo_actions();
        for (pane, file, _) in &loads {
            self.infos[*pane].reset(file);
            self.watch(*pane);
            self.msg_areas[*pane].clear();
            self.open_buttons[*pane].set_file(Some(file));
            self.labels[*pane].set_parent_file(gio::File::NONE);
            self.labels[*pane].set_file(Some(file));
        }
        let weak = self.this.clone();
        doc::add_task(&this, async move {
            for (pane, file, encoding) in loads {
                let Some(diff) = weak.upgrade() else { return };
                diff.load_pane(pane, &file, encoding).await;
            }
            let Some(diff) = weak.upgrade() else { return };
            if diff
                .infos
                .iter()
                .all(|info| info.state.get() == LoadState::Finished)
            {
                diff.compare_loaded().await;
            }
            diff.recompute_label();
        });
    }

    async fn load_pane(&self, pane: usize, file: &gio::File, encoding: Option<gsv::Encoding>) {
        let (buffer, info, area) = (
            &self.buffers[pane],
            &self.infos[pane],
            &self.msg_areas[pane],
        );
        let source = info.source.borrow().clone();
        // 名前付きパイプなどはシークできないため、ストリームとして読み込む
        let is_special = file
            .query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
            == gio::FileType::Special;
        let stream = if is_special {
            file.read_future(glib::Priority::DEFAULT).await.ok()
        } else {
            None
        };
        let loader = match stream {
            Some(stream) => gsv::FileLoader::from_stream(buffer, &source, &stream),
            None => gsv::FileLoader::new(buffer, &source),
        };
        let candidates = encoding.map_or_else(candidate_encodings, |encoding| vec![encoding]);
        if !candidates.is_empty() {
            set_candidate_encodings(&loader, &candidates);
        }

        let result = self.run_loader(buffer, &loader).await;
        // エラーの種類により、loader が開始した user action が終了されないことがある
        while self.open_actions[pane].get() > 0 {
            buffer.end_user_action();
        }
        info.state.set(match result {
            Ok(()) => LoadState::Finished,
            Err(_) => LoadState::Error,
        });
        let name = file.parse_name();
        let problem = gettext("There was a problem opening the file “%s”.").replace("%s", &name);
        match result {
            Ok(()) => {}
            Err(LoadError::LongLine(message)) => {
                self.show_long_line_prompt(pane, &problem, &message);
            }
            // 変換できないバイトは、loader により \00 のような16進数の表記に置き換えられる
            Err(LoadError::Loader(e))
                if e.matches(gsv::FileLoaderError::ConversionFallback)
                    && buffer
                        .text(&buffer.start_iter(), &buffer.end_iter(), false)
                        .contains("\\00") =>
            {
                let root = self.root.clone();
                let file = file.clone();
                area.show_action(
                    "dialog-warning-symbolic",
                    &gettext("File %s appears to be a binary file.").replace("%s", &name),
                    &gettext("Do you want to open the file using the default application?"),
                    &gettext("Open"),
                    move || files::open_external(&file, 0, &root),
                );
            }
            Err(LoadError::Loader(e)) => {
                area.show_dismissable("dialog-error-symbolic", &problem, e.message());
            }
        }

        let encoding = info.encoding().unwrap_or_else(gsv::Encoding::utf8);
        self.status_bars[pane].set_encoding(&encoding);
        self.undo.borrow_mut().checkpoint(pane);
        // 読み込み元と異なる場所へ保存する場合は、保存が必要な状態として扱う
        buffer.set_modified(info.save_file.borrow().is_some());
        info.update_mtime();
        self.update_writable(pane);
    }

    async fn run_loader(
        &self,
        buffer: &MeldBuffer,
        loader: &gsv::FileLoader,
    ) -> Result<(), LoadError> {
        let (mut finished, mut progress) = loader.load_future(glib::Priority::DEFAULT);
        let mut checked = 0;
        loop {
            // 読み込み途中の最終行は、次の回に確認する
            match select(finished, progress.next()).await {
                Either::Left((result, _)) => {
                    result.map_err(LoadError::Loader)?;
                    return self.check_line_length(buffer, checked..buffer.line_count());
                }
                Either::Right((_, rest)) => finished = rest,
            }
            let last = buffer.line_count() - 1;
            self.check_line_length(buffer, checked..last)?;
            checked = last;
        }
    }

    fn check_line_length(
        &self,
        buffer: &MeldBuffer,
        mut lines: std::ops::Range<i32>,
    ) -> Result<(), LoadError> {
        if self.force_load.get() {
            return Ok(());
        }
        let length = |line| {
            buffer
                .iter_at_line(line)
                .map_or(0, |iter| iter.chars_in_line())
        };
        let Some(line) = lines.find(|&line| length(line) > LINE_LENGTH_LIMIT) else {
            return Ok(());
        };
        let message = gettext(
            "Line {line_number} exceeded maximum line length ({line_length} > \
             {LINE_LENGTH_LIMIT}).\n\nLoading files with very long lines may make Meld slow or \
             unresponsive.",
        );
        let message = message
            .replace("{line_number}", &(line + 1).to_string())
            .replace("{line_length}", &length(line).to_string())
            .replace("{LINE_LENGTH_LIMIT}", &LINE_LENGTH_LIMIT.to_string());
        Err(LoadError::LongLine(message))
    }

    fn show_long_line_prompt(&self, pane: usize, primary: &str, secondary: &str) {
        self.show_message(
            pane,
            Some("dialog-warning-symbolic"),
            primary,
            Some(secondary),
            &[
                (&gettext("Hi_de"), gtk::ResponseType::Close),
                (&gettext("_Load anyway"), gtk::ResponseType::Ok),
            ],
            |diff| {
                diff.force_load.set(true);
                diff.reload();
            },
        );
    }

    fn reload(&self) {
        let files = self.infos.iter().map(FileInfo::file).collect();
        self.set_files(files, self.infos.iter().map(FileInfo::encoding).collect());
    }

    /// 未保存の変更の破棄を確認した上で、ペインのファイルを置き換える
    fn replace_file(&self, pane: usize, file: gio::File, encoding: Option<gsv::Encoding>) {
        let Some(diff) = self.this.upgrade() else {
            return;
        };
        glib::spawn_future_local(async move {
            if diff.confirm_discard(pane..pane + 1).await {
                diff.load(vec![(pane, file, encoding)]);
            }
        });
    }

    fn drop_files(self: &Rc<Self>, pane: usize, files: Vec<gio::File>) {
        if files.len() == self.num_panes {
            let diff = self.clone();
            glib::spawn_future_local(async move {
                if diff.confirm_discard(0..diff.num_panes).await {
                    diff.set_files(files.into_iter().map(Some).collect(), Vec::new());
                }
            });
        } else if let [file] = files.as_slice() {
            self.replace_file(pane, file.clone(), None);
        }
    }

    /// 他のプログラムによる変更を監視する
    fn watch(&self, pane: usize) {
        let info = &self.infos[pane];
        info.monitor.take();
        let Some(file) = info.file() else { return };
        // 監視に対応しない場所のファイルも、比較自体は可能
        let Ok(monitor) = file.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE)
        else {
            return;
        };
        let this = self.this.clone();
        monitor.connect_changed(move |_, file, _, _| {
            let Some(diff) = this.upgrade() else { return };
            let info = &diff.infos[pane];
            let mtime = query_mtime(file);
            let old = info.disk_mtime.get();
            info.disk_mtime.set(mtime.or(old));
            if old.is_some() && mtime > old {
                diff.on_changed_on_disk(pane, file);
            }
        });
        info.monitor.replace(Some(monitor));
    }

    fn on_changed_on_disk(&self, pane: usize, file: &gio::File) {
        let this = self.this.clone();
        self.msg_areas[pane].show_action(
            "dialog-warning-symbolic",
            &gettext("File %s has changed on disk").replace("%s", &file.parse_name()),
            &gettext("Do you want to reload the file?"),
            &gettext("_Reload"),
            move || {
                let Some(diff) = this.upgrade() else { return };
                let info = &diff.infos[pane];
                if let Some(file) = info.file() {
                    diff.replace_file(pane, file, info.encoding());
                }
            },
        );
    }

    /// 読み込み中のバッファも変更ありとなるが、途中までの内容を保存の対象としない
    fn is_unsaved(&self, pane: usize) -> bool {
        self.buffers[pane].is_modified() && self.infos[pane].state.get() != LoadState::Loading
    }

    fn has_unsaved(&self) -> bool {
        (0..self.num_panes).any(|pane| self.is_unsaved(pane))
    }

    /// 未保存の変更を破棄してよい場合に true を返す
    #[allow(deprecated)]
    async fn confirm_discard(&self, panes: std::ops::Range<usize>) -> bool {
        let unsaved: Vec<String> = panes
            .filter(|&pane| self.is_unsaved(pane))
            .map(|pane| format!("\t• {}", self.infos[pane].label()))
            .collect();
        if unsaved.is_empty() {
            return true;
        }
        let path = format!("{RESOURCE_BASE}/ui/revert-dialog.ui");
        let builder = gtk::Builder::from_resource(&path);
        let dialog: gtk::MessageDialog = builder.object("revert_dialog").unwrap();
        let window = self.root.root().and_downcast::<gtk::Window>();
        dialog.set_transient_for(window.as_ref());
        let files = gtk::Label::builder()
            .label(unsaved.join("\n"))
            .xalign(0.0)
            .build();
        if let Ok(area) = dialog.message_area().downcast::<gtk::Box>() {
            area.append(&files);
        }
        let response = dialog.run_future().await;
        dialog.destroy();
        response == gtk::ResponseType::Ok
    }

    pub fn set_merge_output(&self, file: &gio::File) {
        if self.num_panes < 2 {
            return;
        }
        let info = &self.infos[1];
        info.save_file.replace(Some(file.clone()));
        info.label.replace(Some(files::path_or_uri(file)));
        self.labels[1].set_file(Some(file));
        self.update_writable(1);
    }

    pub fn set_meta(&self, meta: Meta) {
        for (widget, label) in self.labels.iter().zip(&meta.labels) {
            widget.set_custom_label(label.clone());
        }
        self.meta.replace(meta);
        self.recompute_label();
    }

    fn update_writable(&self, pane: usize) {
        let writable = self.infos[pane].writable();
        self.recompute_label();
        self.readonly_toggles[pane].set_visible(!writable);
        self.set_editable(pane, writable);
    }

    fn set_editable(&self, pane: usize, editable: bool) {
        let toggle = &self.readonly_toggles[pane];
        toggle.set_active(!editable);
        if let Some(image) = toggle.child().and_downcast::<gtk::Image>() {
            image.set_icon_name(Some(if editable {
                "changes-allow-symbolic"
            } else {
                "changes-prevent-symbolic"
            }));
        }
        self.views[pane].set_editable(editable);
        self.on_cursor_moved(true);
        self.update_merge_actions();
    }

    fn recompute_label(&self) {
        self.update_save_actions();
        let names: Vec<String> = self.infos.iter().map(FileInfo::label).collect();
        let mut titles = shorten_names(&names);
        for (pane, title) in titles.iter_mut().enumerate() {
            let modified = self.buffers[pane].is_modified();
            if modified {
                title.push('*');
            }
            let button = &self.save_buttons[pane];
            button.set_sensitive(modified);
            if let Some(image) = button.child().and_downcast::<gtk::Image>() {
                image.set_icon_name(Some(if self.infos[pane].writable() {
                    "document-save-symbolic"
                } else {
                    "document-save-as-symbolic"
                }));
            }
        }
        let targets: Vec<_> = self.infos.iter().map(FileInfo::target).collect();
        let parent = files::shared_parent(&targets);
        for label in &self.labels {
            label.set_parent_file(parent.as_ref());
        }
        let mut tooltip = vec![gettext("File comparison:")];
        match self.meta.borrow().tab_label.clone() {
            Some(label) => {
                tooltip.push(label.clone());
                self.base.set_title(label, &tooltip);
            }
            None => {
                tooltip.extend(names);
                self.base.set_title(titles.join(" — "), &tooltip);
            }
        }
    }

    fn spawn_save(&self, pane: usize, save_as: bool) {
        let Some(diff) = self.this.upgrade() else {
            return;
        };
        glib::spawn_future_local(async move { diff.save(pane, save_as, false).await });
    }

    /// 保存に成功した場合に true を返す
    async fn save(&self, pane: usize, save_as: bool, overwrite: bool) -> bool {
        let info = &self.infos[pane];
        if info.state.get() == LoadState::Loading {
            return false;
        }
        let mut target = info.target().filter(|_| !save_as && info.writable());
        let selected = target.is_none();
        if selected {
            let title = match pane {
                0 => gettext("Save Left Pane As"),
                1 if self.num_panes == 3 => gettext("Save Middle Pane As"),
                _ => gettext("Save Right Pane As"),
            };
            target = dialogs::save_as(&title, &self.root).await;
        }
        let Some(target) = target else { return false };

        let closing = self.base.state.get() == State::Closing;
        if !selected && !overwrite && info.mtime.get() != info.disk_mtime.get() {
            self.show_overwrite_prompt(pane, &target, closing);
            return false;
        }
        let source = info.source.borrow().clone();
        let saver = gsv::FileSaver::with_target(&self.buffers[pane], &source, &target);
        if overwrite {
            saver.set_flags(gsv::FileSaverFlags::IGNORE_MODIFICATION_TIME);
        }
        // 自身による保存を、外部からの変更として通知しない
        info.monitor.take();
        let result = saver.save_future(glib::Priority::DEFAULT).0.await;
        if let Err(e) = result {
            self.watch(pane);
            self.show_save_error(&target, &saver, &e);
            self.base.set_state(State::SavingError);
            return false;
        }
        if selected {
            info.label.replace(Some(files::path_or_uri(&target)));
            info.file.replace(Some(target.clone()));
            info.save_file.take();
            self.labels[pane].set_custom_label(None::<String>);
            self.labels[pane].set_file(Some(&target));
            self.open_buttons[pane].set_file(Some(&target));
        }
        let had_error = info.state.get() == LoadState::Error;
        if had_error {
            info.state.set(LoadState::Finished);
        }
        info.update_mtime();
        self.watch(pane);
        self.undo.borrow_mut().checkpoint(pane);
        self.buffers[pane].set_modified(false);
        if selected || had_error {
            self.update_writable(pane);
        }
        self.recompute_label();
        if pane == 1 && self.num_panes == 3 {
            self.middle_saved.set(true);
        }
        if let Some(path) = target.path() {
            self.base.emit(Event::FileChanged(path));
        }
        if self.base.state.get() == State::SavingError {
            self.base.set_state(State::Normal);
        }
        true
    }

    /// closing はタブを閉じる途中の保存かどうかを表す
    fn show_overwrite_prompt(&self, pane: usize, file: &gio::File, closing: bool) {
        let this = self.this.clone();
        self.msg_areas[pane].show(
            Some("dialog-warning-symbolic"),
            &gettext("File %s has changed on disk since it was opened")
                .replace("%s", &file.parse_name()),
            Some(&gettext(
                "If you save it, any external changes will be lost.",
            )),
            &[
                (&gettext("Save Anyway"), gtk::ResponseType::Accept),
                (&gettext("Don’t Save"), gtk::ResponseType::Close),
            ],
            move |response| {
                let Some(diff) = this.upgrade() else { return };
                if response == gtk::ResponseType::Accept {
                    glib::spawn_future_local(async move {
                        if diff.save(pane, false, true).await && closing && !diff.has_unsaved() {
                            diff.request_close();
                        }
                    });
                }
            },
        );
    }

    fn show_save_error(&self, file: &gio::File, saver: &gsv::FileSaver, error: &glib::Error) {
        let name = file.parse_name();
        let secondary = if error.matches(gio::IOErrorEnum::InvalidData) {
            let encoding = saver
                .property::<Option<gsv::Encoding>>("encoding")
                .unwrap_or_else(gsv::Encoding::utf8);
            gettext(
                "File “{}” contains characters that can’t be encoded using its current encoding \
                 “{}”.",
            )
            .replacen("{}", &name, 1)
            .replacen("{}", &encoding.to_str(), 1)
        } else {
            gettext("Couldn’t save file due to:\n%s").replace("%s", error.message())
        };
        let primary = gettext("Could not save file %s.").replace("%s", &name);
        dialogs::error(&self.root, &primary, &secondary);
    }

    fn swap(&self) {
        // ファイルを開いていないペインも、未保存の内容がなければ入れ替えられる
        if self.buffers.iter().any(|buffer| buffer.is_modified()) {
            dialogs::error(
                &self.root,
                &gettext("Can't swap unsaved files"),
                &gettext("Files must be saved to disk before swapping panes."),
            );
            return;
        }
        if self.meta.borrow().tab_label.is_some() {
            dialogs::error(
                &self.root,
                &gettext("Can't swap version control comparisons"),
                &gettext("Swapping panes is not supported in version control mode."),
            );
            return;
        }
        let files: Vec<_> = self.infos.iter().rev().map(FileInfo::file).collect();
        let labels: Vec<_> = self
            .labels
            .iter()
            .rev()
            .map(PathLabel::custom_label)
            .collect();
        let empty: Vec<usize> = (0..self.num_panes)
            .filter(|&pane| files[pane].is_none())
            .collect();
        self.set_files(files, Vec::new());
        empty.into_iter().for_each(|pane| self.clear_pane(pane));
        for (pane, label) in labels.into_iter().enumerate() {
            if label.is_some() {
                self.infos[pane].label.replace(label.clone());
            }
            self.labels[pane].set_custom_label(label);
        }
    }

    /// ファイルを開いていない状態に戻す。履歴に残さないため、読み込みの完了前に実行する
    fn clear_pane(&self, pane: usize) {
        let info = &self.infos[pane];
        info.file.take();
        info.save_file.take();
        info.label.take();
        info.source.take();
        info.monitor.take();
        info.mtime.take();
        info.disk_mtime.take();
        self.msg_areas[pane].clear();
        self.open_buttons[pane].set_file(gio::File::NONE);
        self.labels[pane].set_file(gio::File::NONE);
        self.buffers[pane].set_text("");
        self.buffers[pane].set_modified(false);
        self.readonly_toggles[pane].set_visible(false);
        self.set_editable(pane, true);
    }

    async fn confirm_close(&self) {
        // 確認の表示中に再び要求された場合
        if self.base.state.get() == State::Closing {
            return;
        }
        self.base.set_state(State::Closing);
        if self.has_unsaved() {
            let Some(panes) = self.ask_panes_to_save().await else {
                self.base.set_state(State::Normal);
                return;
            };
            if let Some(panes) = panes {
                for pane in panes {
                    self.save(pane, false, false).await;
                }
                // 保存に失敗したものと、保存の対象から外したものは、破棄せずにタブに残す
                if self.has_unsaved() {
                    self.base.set_state(State::Normal);
                    return;
                }
            }
        }
        self.confirm_resolved().await;
        for info in &self.infos {
            info.monitor.take();
        }
        self.base.close();
    }

    /// 保存するペイン(すべて破棄する場合は None)を返す。閉じる操作が取り消された場合は外側が None
    async fn ask_panes_to_save(&self) -> Option<Option<Vec<usize>>> {
        let builder =
            gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/save-confirm-dialog.ui"));
        let dialog: adw::AlertDialog = builder.object("save-confirm-dialog").unwrap();
        let group = dialog
            .extra_child()
            .and_downcast::<adw::PreferencesGroup>()
            .unwrap();
        let mut checks = Vec::new();
        for (pane, info) in self.infos.iter().enumerate() {
            let is_unsaved = self.is_unsaved(pane);
            let check = gtk::CheckButton::builder()
                .sensitive(is_unsaved)
                .active(is_unsaved)
                .valign(gtk::Align::Center)
                .build();
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(info.label())
                .build();
            row.add_prefix(&check);
            row.set_activatable_widget(Some(&check));
            group.add(&row);
            checks.push(check);
        }
        match dialog.choose_future(Some(&self.root)).await.as_str() {
            "save" => {
                let selected = checks
                    .iter()
                    .enumerate()
                    .filter(|(_, check)| check.is_active());
                Some(Some(selected.map(|(pane, _)| pane).collect()))
            }
            "discard" => Some(None),
            _ => None,
        }
    }

    /// バージョン管理の競合を編集して保存した場合に、解決済みとするかを確認する
    async fn confirm_resolved(&self) {
        let meta = self.meta.borrow().clone();
        let (Some(parent), Some(target)) = (meta.parent.clone(), self.infos.get(1)) else {
            return;
        };
        let Some(path) = target.target().and_then(|file| file.path()) else {
            return;
        };
        if !meta.prompt_resolve || !self.middle_saved.get() || !parent.can_resolve() {
            return;
        }
        let confirmed = dialogs::confirm(
            &self.root,
            &gettext("Mark conflict as resolved?"),
            &gettext("If the conflict was resolved successfully, you may mark it as resolved now."),
            &gettext("Mark _Resolved"),
            false,
        )
        .await;
        if confirmed {
            parent.resolve(&path).await;
        }
    }

    pub fn num_panes(&self) -> usize {
        self.num_panes
    }

    /// 各ペインの表示名と全文
    pub fn contents(&self) -> Vec<(String, glib::GString)> {
        let text =
            |buffer: &MeldBuffer| buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        self.infos
            .iter()
            .zip(&self.buffers)
            .map(|(info, buffer)| (info.label(), text(buffer)))
            .collect()
    }
}
