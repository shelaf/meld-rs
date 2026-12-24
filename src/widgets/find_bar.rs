// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2009 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2012-2026 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/findbar.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use gtk::{gdk, glib};
use sourceview5 as gsv;
use sourceview5::prelude::*;

use super::source_view::MeldSourceView;
use crate::config::RESOURCE_BASE;

thread_local! {
    /// タブをまたいで引き継ぐ直前の検索文字列
    static LAST_SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
}

pub struct FindBar {
    pub root: gtk::Grid,
    find_entry: gtk::SearchEntry,
    replace_entry: gtk::Entry,
    replace_buttons: [gtk::Button; 2],
    wrap_box: gtk::Box,
    settings: gsv::SearchSettings,
    contexts: Vec<(MeldSourceView, gsv::SearchContext)>,
    active: Cell<Option<usize>>,
    /// 検索文字列を設定する間は、カーソルの移動を伴う検索を実行しない
    prefilling: Cell<bool>,
}

impl FindBar {
    pub fn new(views: &[MeldSourceView]) -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/findbar.ui"));
        let button = |name: &str| builder.object::<gtk::Button>(name).unwrap();
        let settings = gsv::SearchSettings::builder().wrap_around(true).build();
        for (name, property) in [
            ("match_case", "case-sensitive"),
            ("whole_word", "at-word-boundaries"),
            ("regex", "regex-enabled"),
        ] {
            let check: gtk::CheckButton = builder.object(name).unwrap();
            check.bind_property("active", &settings, property).build();
        }
        let contexts = views.iter().map(|view| {
            let context = gsv::SearchContext::new(&view.meld_buffer(), Some(&settings));
            context.set_highlight(false);
            (view.clone(), context)
        });
        let bar = Rc::new(Self {
            root: builder.object("root").unwrap(),
            find_entry: builder.object("find_entry").unwrap(),
            replace_entry: builder.object("replace_entry").unwrap(),
            replace_buttons: [button("replace_button"), button("replace_all_button")],
            wrap_box: builder.object("wrap_box").unwrap(),
            contexts: contexts.collect(),
            settings,
            active: Cell::default(),
            prefilling: Cell::default(),
        });
        bar.root.set_visible(false);
        bar.set_replace_mode(false);

        let weak = Rc::downgrade(&bar);
        let connect = |name: &str, run: fn(&Self)| {
            let weak: Weak<Self> = weak.clone();
            button(name).connect_clicked(move |_| {
                if let Some(bar) = weak.upgrade() {
                    run(&bar);
                }
            });
        };
        connect("find_next_button", |bar| bar.find_next(false));
        connect("find_previous_button", |bar| bar.find_next(true));
        connect("replace_button", Self::replace);
        connect("replace_all_button", Self::replace_all);
        connect("toggle_replace_button", |bar| {
            bar.set_replace_mode(!WidgetExt::is_visible(&bar.replace_entry));
        });

        bar.find_entry.connect_search_changed(glib::clone!(
            #[weak]
            bar,
            move |entry| {
                LAST_SEARCH.set(entry.text().into());
                bar.settings
                    .set_search_text(Some(&*entry.text()).filter(|text| !text.is_empty()));
                if !bar.prefilling.take() {
                    bar.find(0, false);
                }
                bar.update_match_state();
            }
        ));
        bar.find_entry.connect_activate(glib::clone!(
            #[weak]
            bar,
            move |_| bar.find_next(false)
        ));
        bar.find_entry.connect_stop_search(glib::clone!(
            #[weak]
            bar,
            move |_| bar.hide()
        ));
        bar.replace_entry.connect_activate(glib::clone!(
            #[weak]
            bar,
            move |_| bar.replace()
        ));
        for (index, (_, context)) in bar.contexts.iter().enumerate() {
            context.connect_occurrences_count_notify(glib::clone!(
                #[weak]
                bar,
                move |_| {
                    if bar.active.get() == Some(index) {
                        bar.update_match_state();
                    }
                }
            ));
        }
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(glib::clone!(
            #[weak]
            bar,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, key, _, state| {
                if key != gdk::Key::Return || !state.contains(gdk::ModifierType::SHIFT_MASK) {
                    return glib::Propagation::Proceed;
                }
                bar.find(1, true);
                glib::Propagation::Stop
            }
        ));
        bar.find_entry.add_controller(keys);
        bar
    }

    fn set_replace_mode(&self, replace: bool) {
        self.replace_entry.set_visible(replace);
        for button in &self.replace_buttons {
            button.set_visible(replace);
        }
        self.root.set_row_spacing(if replace { 6 } else { 0 });
    }

    pub fn hide(&self) {
        if !self.root.is_visible() {
            return;
        }
        self.root.set_visible(false);
        self.wrap_box.set_visible(false);
        for (_, context) in &self.contexts {
            context.set_highlight(false);
        }
        if let Some((view, _)) = self.active() {
            view.grab_focus();
        }
    }

    fn active(&self) -> Option<&(MeldSourceView, gsv::SearchContext)> {
        self.contexts.get(self.active.get()?)
    }

    /// 検索対象のペインを切り替える
    pub fn set_pane(&self, pane: usize) {
        self.active.set(Some(pane));
        self.update_match_state();
    }

    fn update_match_state(&self) {
        // 他のペインに一致があっても、対象のペインになければエラー表示とする
        let missing = self
            .active()
            .is_some_and(|(_, context)| context.occurrences_count() == 0);
        if missing && !self.find_entry.text().is_empty() {
            self.find_entry.add_css_class("error");
        } else {
            self.find_entry.remove_css_class("error");
        }
    }

    pub fn start(&self, pane: usize, replace: bool, selected: Option<&str>) {
        self.set_replace_mode(replace);
        self.set_pane(pane);
        let text = selected.map_or_else(|| LAST_SEARCH.with_borrow(Clone::clone), str::to_string);
        if !text.is_empty() && self.find_entry.text() != text {
            self.prefilling.set(true);
            self.find_entry.set_text(&text);
        }
        for (_, context) in &self.contexts {
            context.set_highlight(true);
        }
        self.root.set_visible(true);
        self.find_entry.grab_focus();
        self.find_entry.select_region(0, -1);
    }

    pub fn find_again(&self, pane: usize, backwards: bool) {
        self.set_pane(pane);
        self.find_next(backwards);
    }

    fn find_next(&self, backwards: bool) {
        self.find(1, backwards);
    }

    /// カーソルから offset 文字後ろを起点に検索し、一致した範囲を選択する
    fn find(&self, offset: i32, backwards: bool) -> Option<(gtk::TextIter, gtk::TextIter)> {
        let (view, context) = self.active()?;
        // 検索欄の変更通知は遅延するため、直後の検索でも最新の文字列を使用する
        let text = self.find_entry.text();
        self.settings
            .set_search_text(Some(&*text).filter(|text| !text.is_empty()));
        let buffer = view.buffer();
        let mut iter = buffer.iter_at_mark(&buffer.get_insert());
        let found = if backwards {
            context.backward(&iter)
        } else {
            iter.forward_chars(offset);
            context.forward(&iter)
        };
        self.wrap_box
            .set_visible(found.is_some_and(|(_, _, wrapped)| wrapped));
        let Some((start, end, _)) = found else {
            buffer.place_cursor(&buffer.iter_at_mark(&buffer.get_insert()));
            return None;
        };
        buffer.select_range(&start, &end);
        view.scroll_to_mark(&buffer.get_insert(), 0.25, true, 0.5, 0.5);
        Some((start, end))
    }

    fn replace(&self) {
        let Some((view, context)) = self.active() else {
            return;
        };
        let selected = view.buffer().selection_bounds();
        let Some((mut start, mut end)) = self.find(0, false) else {
            return;
        };
        // 一致した範囲が既に選択されている場合のみ置換し、それ以外は選択に留める
        if selected == Some((start, end)) && view.is_editable() {
            let text = self.replace_entry.text();
            if let Err(e) = context.replace(&mut start, &mut end, &text) {
                glib::g_warning!("meld", "{e}");
                return;
            }
            self.find(0, false);
        }
    }

    fn replace_all(&self) {
        let Some((view, context)) = self.active().filter(|(view, _)| view.is_editable()) else {
            return;
        };
        let buffer = view.buffer();
        let saved = buffer.create_mark(None, &buffer.iter_at_mark(&buffer.get_insert()), true);
        if let Err(e) = context.replace_all(&self.replace_entry.text()) {
            glib::g_warning!("meld", "{e}");
        }
        buffer.place_cursor(&buffer.iter_at_mark(&saved));
        buffer.delete_mark(&saved);
        view.scroll_to_mark(&buffer.get_insert(), 0.25, true, 0.5, 0.5);
    }
}
