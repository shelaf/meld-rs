// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/meldwindow.py を Rust へ移植したもの

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gdk, gio, glib};

use crate::archive;
use crate::config::{APPLICATION_ID, RESOURCE_BASE};
use crate::dialogs;
use crate::dirdiff::DirDiff;
use crate::doc::{DiffOptions, Doc, Event, State};
use crate::filediff::FileDiff;
use crate::files;
use crate::filters::FilterEntry;
use crate::imagediff::{ImageDiff, files_are_images};
use crate::new_diff::NewDiffTab;
use crate::recent::{self, RecentType};
use crate::settings::{load_schema, meld_settings};
use crate::vcview::VcView;

struct Tab {
    doc: Rc<dyn Doc>,
    on_close: Option<Box<dyn FnOnce()>>,
}

pub struct Window {
    pub window: adw::ApplicationWindow,
    builder: gtk::Builder,
    tabs: adw::TabView,
    docs: RefCell<HashMap<gtk::Widget, Tab>>,
    stop: gio::SimpleAction,
    /// すべてのタブを閉じた後にウィンドウを閉じる
    closing: Cell<bool>,
}

impl Window {
    pub fn new(app: &adw::Application) -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/appwindow.ui"));
        let window = Rc::new(Self {
            window: builder.object("root").unwrap(),
            tabs: builder.object("tabview").unwrap(),
            builder,
            docs: RefCell::default(),
            stop: gio::SimpleAction::new("stop", None),
            closing: Cell::default(),
        });
        window.window.set_application(Some(app));
        window.window.set_icon_name(Some(APPLICATION_ID));
        window.setup_actions();
        window.setup_state();
        window.setup_signals();
        window.update_text_filters();
        window.update_file_filters();
        window.on_page_selected();
        window
    }

    fn object<T: IsA<glib::Object>>(&self, name: &str) -> T {
        self.builder.object(name).unwrap()
    }

    fn setup_actions(self: &Rc<Self>) {
        let window = self;
        let close = gio::SimpleAction::new("close", None);
        close.connect_activate(glib::clone!(
            #[weak]
            window,
            move |_, _| {
                if let Some(doc) = window.current() {
                    doc.request_close();
                }
            }
        ));
        let new_tab = gio::SimpleAction::new("new-tab", None);
        new_tab.connect_activate(glib::clone!(
            #[weak]
            window,
            move |_, _| window.new_tab()
        ));
        let menu = gio::SimpleAction::new("gear-menu", None);
        let button: gtk::MenuButton = self.object("gear_menu_button");
        menu.connect_activate(move |_, _| button.popup());
        self.stop.set_enabled(false);
        self.stop.connect_activate(glib::clone!(
            #[weak]
            window,
            move |_, _| {
                if let Some(doc) = window.current() {
                    doc.stop();
                }
            }
        ));
        for action in [&close, &new_tab, &menu, &self.stop] {
            self.window.add_action(action);
        }
        let fullscreen = gio::PropertyAction::new("fullscreen", &self.window, "fullscreened");
        self.window.add_action(&fullscreen);
    }

    fn setup_state(&self) {
        let settings = load_schema("io.github.shelaf.meldrs.WindowState");
        for (key, property) in [
            ("width", "default-width"),
            ("height", "default-height"),
            ("is-maximized", "maximized"),
        ] {
            settings
                .bind(key, &self.window, property)
                .flags(gio::SettingsBindFlags::GET_NO_CHANGES)
                .build();
        }
    }

    fn setup_signals(self: &Rc<Self>) {
        let window = self;
        self.window.connect_close_request(glib::clone!(
            #[weak]
            window,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| {
                if window.is_empty() {
                    return glib::Propagation::Proceed;
                }
                window.closing.set(true);
                window.close_last_tab();
                glib::Propagation::Stop
            }
        ));
        self.tabs.connect_selected_page_notify(glib::clone!(
            #[weak]
            window,
            move |_| window.on_page_selected()
        ));
        self.tabs.connect_close_page(glib::clone!(
            #[weak]
            window,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |tabs, page| {
                let doc = window
                    .docs
                    .borrow()
                    .get(&page.child())
                    .map(|tab| tab.doc.clone());
                tabs.close_page_finish(page, doc.is_none());
                if let Some(doc) = doc {
                    doc.request_close();
                }
                glib::Propagation::Stop
            }
        ));

        let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        drop.connect_drop(glib::clone!(
            #[weak]
            window,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(list) = value.get::<gdk::FileList>() else {
                    return false;
                };
                let files: Vec<_> = list.files().into_iter().map(Some).collect();
                glib::spawn_future_local(async move {
                    if let Err(e) = window.open(files, DiffOptions::default(), false).await {
                        glib::g_warning!("meld", "{e}");
                    }
                });
                true
            }
        ));
        self.window.add_controller(drop);

        recent::setup_selector(
            &self.object("recent_popover"),
            glib::clone!(
                #[weak]
                window,
                move |uri| {
                    if let Err(e) = window.open_recent(&gio::File::for_uri(&uri)) {
                        dialogs::error(&window.window, &e, &uri);
                    }
                }
            ),
        );

        let settings = meld_settings();
        for (signal, update) in [
            (
                "text-filters-changed",
                Self::update_text_filters as fn(&Self),
            ),
            ("file-filters-changed", Self::update_file_filters),
        ] {
            let weak = Rc::downgrade(self);
            let handler = settings.connect_closure(
                signal,
                false,
                glib::closure_local!(move |_: glib::Object| {
                    if let Some(window) = weak.upgrade() {
                        update(&window);
                    }
                }),
            );
            let handler = Cell::new(Some(handler));
            self.window.connect_destroy(move |_| {
                if let Some(handler) = handler.take() {
                    meld_settings().disconnect(handler);
                }
            });
        }
    }

    fn update_text_filters(&self) {
        let filters = meld_settings().text_filters();
        self.replace_filters("text-filter-menu", None, "text-custom-filter", &filters);
    }

    fn update_file_filters(&self) {
        let title = gettext("Filename");
        let filters = meld_settings().file_filters();
        self.replace_filters(
            "folder-status-filter-menu",
            Some(&title),
            "folder-custom-filter",
            &filters,
        );
    }

    fn replace_filters(
        &self,
        menu: &str,
        title: Option<&str>,
        action: &str,
        filters: &[FilterEntry],
    ) {
        let items = gio::Menu::new();
        for (index, filter) in filters.iter().enumerate() {
            items.append(Some(&filter.label), Some(&format!("view.{action}-{index}")));
        }
        let section = gio::MenuItem::new_section(title, &items);
        section.set_attribute_value("id", Some(&"custom-filter-section".to_variant()));
        let menu: gio::Menu = self.object(menu);
        let is_target = |index: &i32| {
            let id = menu.item_attribute_value(*index, "id", None);
            id.is_some_and(|id| id.str() == Some("custom-filter-section"))
        };
        if let Some(index) = (0..menu.n_items()).find(is_target) {
            menu.remove(index);
            menu.insert_item(index, &section);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.n_pages() == 0
    }

    fn doc(&self, page: &adw::TabPage) -> Option<Rc<dyn Doc>> {
        self.docs
            .borrow()
            .get(&page.child())
            .map(|tab| tab.doc.clone())
    }

    fn current(&self) -> Option<Rc<dyn Doc>> {
        self.doc(&self.tabs.selected_page()?)
    }

    fn on_page_selected(&self) {
        let toolbar: gtk::Box = self.object("view_toolbar");
        while let Some(child) = toolbar.first_child() {
            toolbar.remove(&child);
        }
        let doc = self.current();
        let actions = doc.as_ref().map(|doc| &doc.base().actions);
        self.window.insert_action_group("view", actions);
        let visible = doc.as_ref().map(|doc| doc.visibility()).unwrap_or_default();
        for (name, visible) in [
            ("text_filter_button", visible.text),
            ("text_display_button", visible.text),
            ("folder_filter_button", visible.folder),
            ("vc_filter_button", visible.vc),
            ("next_conflict_button", visible.conflicts),
            ("previous_conflict_button", visible.conflicts),
        ] {
            self.object::<gtk::Widget>(name).set_visible(visible);
        }
        if let Some(doc) = &doc {
            if let Some(widget) = doc.toolbar() {
                toolbar.append(&widget);
            }
            doc.on_selected();
        }
        self.update_busy();
    }

    fn update_busy(&self) {
        let doc = self.current();
        self.stop
            .set_enabled(doc.as_ref().is_some_and(|doc| doc.base().is_busy()));
        // 選択中のタブを優先し、他のタブの処理も表示する
        let docs = self.docs.borrow();
        let others = docs.values().map(|tab| &tab.doc);
        let running: Vec<_> = doc
            .iter()
            .chain(others)
            .filter(|doc| doc.base().is_busy())
            .collect();
        let busy = !running.is_empty();
        let progress = running
            .iter()
            .map(|doc| doc.base().progress.borrow().clone())
            .find(|text| !text.is_empty());
        let spinner: gtk::Spinner = self.object("spinner");
        // SSH による X11 の転送では、アニメーションの負荷が大きい
        let is_remote = ["DISPLAY", "SSH_CONNECTION"]
            .iter()
            .all(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        let busy = busy && !is_remote;
        spinner.set_visible(busy);
        spinner.set_spinning(busy);
        spinner.set_tooltip_text(progress.as_deref());
    }

    fn append(self: &Rc<Self>, doc: Rc<dyn Doc>, focus: bool) {
        let child = doc.root();
        let page = self.tabs.append(&child);
        let weak = Rc::downgrade(self);
        let weak_doc = Rc::downgrade(&doc);
        doc.base().connect(move |event| {
            if let (Some(window), Some(doc)) = (weak.upgrade(), weak_doc.upgrade()) {
                window.on_event(&doc, event);
            }
        });
        // 一度に多数の比較を開いた場合に、選択中のタブが次々と切り替わらないようにする
        let focus = focus
            || self.current().is_none_or(|doc| {
                let doc: &dyn Any = &*doc;
                doc.is::<DirDiff>() || doc.is::<VcView>()
            });
        self.docs.borrow_mut().insert(
            child,
            Tab {
                doc: doc.clone(),
                on_close: None,
            },
        );
        self.update_title(&doc);
        if focus {
            self.tabs.set_selected_page(&page);
        }
        self.on_page_selected();
    }

    fn update_title(&self, doc: &Rc<dyn Doc>) {
        let page = self.tabs.page(&doc.root());
        page.set_title(&doc.base().title.borrow());
        page.set_tooltip(&doc.base().tooltip.borrow());
    }

    fn on_event(self: &Rc<Self>, doc: &Rc<dyn Doc>, event: Event) {
        match event {
            Event::Closed => self.on_closed(doc),
            Event::CreateDiff(files, options) => {
                if let Err(e) = self.append_diff(files, options) {
                    dialogs::error(&self.window, &e, "");
                }
            }
            Event::Open(kind, files) => {
                let opened = self.append_kind(kind, files, true);
                recent::add_doc(&*opened);
                doc.request_close();
            }
            Event::FileChanged(path) => {
                let docs: Vec<_> = self
                    .docs
                    .borrow()
                    .values()
                    .map(|tab| tab.doc.clone())
                    .collect();
                for other in docs.iter().filter(|other| !Rc::ptr_eq(other, doc)) {
                    other.on_file_changed(&path);
                }
            }
            // タブを閉じる操作が取り消された場合は、ウィンドウも閉じない
            Event::StateChanged(State::Closing) => self.closing.set(false),
            Event::StateChanged(_) => {}
            Event::TitleChanged => self.update_title(doc),
            Event::Busy => self.update_busy(),
        }
    }

    fn on_closed(self: &Rc<Self>, doc: &Rc<dyn Doc>) {
        let child = doc.root();
        let Some(tab) = self.docs.borrow_mut().remove(&child) else {
            return;
        };
        self.tabs.close_page(&self.tabs.page(&child));
        if let Some(on_close) = tab.on_close {
            on_close();
        }
        if self.closing.get() {
            let window = self.clone();
            glib::idle_add_local_once(move || window.close_last_tab());
        }
    }

    /// 比較の呼び出し元であるバージョン管理のタブが最後に閉じられるように、右端から閉じる
    fn close_last_tab(&self) {
        if self.is_empty() {
            self.window.close();
            return;
        }
        let page = self.tabs.nth_page(self.tabs.n_pages() - 1);
        self.tabs.set_selected_page(&page);
        if let Some(doc) = self.doc(&page) {
            doc.request_close();
        }
    }

    /// タブを閉じた後に実行する処理を登録する
    pub fn on_tab_closed(&self, doc: &Rc<dyn Doc>, run: impl FnOnce() + 'static) {
        if let Some(tab) = self.docs.borrow_mut().get_mut(&doc.root()) {
            tab.on_close = Some(Box::new(run));
        }
    }

    pub fn new_tab(self: &Rc<Self>) {
        self.append(NewDiffTab::new(), true);
    }

    fn append_kind(
        self: &Rc<Self>,
        kind: RecentType,
        files: Vec<Option<gio::File>>,
        focus: bool,
    ) -> Rc<dyn Doc> {
        let options = DiffOptions::default();
        match kind {
            RecentType::File => self.append_files(files, options, focus),
            RecentType::Folder => self.append_folders(files, false, focus),
            RecentType::Merge => self.append_files(
                files,
                DiffOptions {
                    auto_merge: true,
                    ..options
                },
                focus,
            ),
            RecentType::VersionControl => {
                self.append_vc(files.into_iter().flatten().next(), false, focus)
            }
        }
    }

    fn append_files(
        self: &Rc<Self>,
        files: Vec<Option<gio::File>>,
        options: DiffOptions,
        focus: bool,
    ) -> Rc<dyn Doc> {
        if !options.auto_merge && files_are_images(&files) {
            let doc = ImageDiff::new(files);
            self.append(doc.clone(), focus);
            return doc;
        }
        let doc = FileDiff::new(files.len(), options.auto_merge);
        self.append(doc.clone(), focus);
        doc.set_files(files, Vec::new());
        if let Some(output) = &options.merge_output {
            doc.set_merge_output(output);
        }
        if let Some(meta) = options.meta {
            doc.set_meta(meta);
        }
        doc
    }

    fn append_folders(
        self: &Rc<Self>,
        files: Vec<Option<gio::File>>,
        auto_compare: bool,
        focus: bool,
    ) -> Rc<dyn Doc> {
        let doc = DirDiff::new(files);
        self.append(doc.clone(), focus);
        if auto_compare {
            doc.auto_compare();
        }
        doc
    }

    fn append_vc(
        self: &Rc<Self>,
        location: Option<gio::File>,
        auto_compare: bool,
        focus: bool,
    ) -> Rc<dyn Doc> {
        let doc = VcView::new();
        self.append(doc.clone(), focus);
        if let Some(path) = location.and_then(|file| file.path()) {
            doc.set_location(&path);
        }
        if auto_compare {
            doc.auto_compare();
        }
        doc
    }

    fn append_diff(
        self: &Rc<Self>,
        files: Vec<Option<gio::File>>,
        options: DiffOptions,
    ) -> Result<Rc<dyn Doc>, String> {
        let folders = files
            .iter()
            .flatten()
            .filter(|file| files::is_directory(file))
            .count();
        if folders == 0 {
            return Ok(self.append_files(files, options, false));
        }
        if folders < files.iter().flatten().count() {
            return Err(gettext("Cannot compare a mixture of files and directories"));
        }
        if let [Some(file)] = files.as_slice() {
            return Ok(self.append_vc(Some(file.clone()), options.auto_compare, false));
        }
        Ok(self.append_folders(files, options.auto_compare, false))
    }

    /// 保存された比較を開く
    pub fn open_recent(self: &Rc<Self>, file: &gio::File) -> Result<Rc<dyn Doc>, String> {
        let (kind, files) =
            recent::read(file).ok_or_else(|| gettext("Error reading saved comparison file"))?;
        let doc = self.append_kind(kind, files.into_iter().map(Some).collect(), true);
        recent::add_doc(&*doc);
        Ok(doc)
    }

    /// ファイルの数と種類に応じた比較を開く
    ///
    /// 1つのファイルを指定した場合は、バージョン管理上の内容との比較が別のタブとして開かれ、
    /// None を返す。アーカイブを開けない場合も、エラーを表示して None を返す。
    pub async fn open(
        self: &Rc<Self>,
        mut files: Vec<Option<gio::File>>,
        options: DiffOptions,
        focus: bool,
    ) -> Result<Option<Rc<dyn Doc>>, String> {
        for file in files.iter_mut().flatten() {
            if archive::is_archive(file) {
                match archive::extract(file).await {
                    Ok(folder) => *file = folder,
                    Err(e) => {
                        let message = gettext("Error mounting archive {uri}: {error}")
                            .replace("{uri}", &file.uri())
                            .replace("{error}", &e);
                        let title = gettext("Failed to mount archive");
                        dialogs::error(&self.window, &title, &message);
                        return Ok(None);
                    }
                }
            }
        }
        let doc = match files.as_slice() {
            [Some(file)] if !file.query_exists(gio::Cancellable::NONE) => {
                return Err(gettext("Cannot compare a non-existent file"));
            }
            [Some(file)] if !files::is_directory(file) => {
                self.open_single(file);
                return Ok(None);
            }
            [Some(file)] => self.append_vc(Some(file.clone()), options.auto_compare, false),
            [_, _] | [_, _, _] => self.append_diff(files, options)?,
            _ => {
                return Err(gettext("too many arguments (wanted 0-3, got %d)")
                    .replace("%d", &files.len().to_string()));
            }
        };
        recent::add_doc(&*doc);
        if focus {
            self.tabs.set_selected_page(&self.tabs.page(&doc.root()));
        }
        Ok(Some(doc))
    }

    /// タブを作成せずに、ファイルをバージョン管理上の内容と比較する
    fn open_single(self: &Rc<Self>, file: &gio::File) {
        let Some(path) = file.path() else { return };
        let view = VcView::new();
        let window = self.clone();
        view.base().connect(move |event| {
            if let Event::CreateDiff(files, options) = event
                && let Err(e) = window.append_diff(files, options)
            {
                dialogs::error(&window.window, &e, "");
            }
        });
        view.compare_file(&path);
        // 比較を開いた後に、ウィンドウへの参照を解放する
        view.base().connect(|_| {});
    }
}
