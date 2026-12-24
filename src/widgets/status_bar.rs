// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2012-2025 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2008 - Jesse van den Kieboom
// Meld の meld/ui/statusbar.py を Rust へ移植したもの

use std::cell::{OnceCell, RefCell};

use gettextrs::gettext;
use gtk::subclass::prelude::*;
use gtk::{glib, pango, prelude::*};
use sourceview5 as gsv;

use super::list_selector::list_selector;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct StatusBar {
        pub encoding: RefCell<Option<gsv::Encoding>>,
        pub language: RefCell<Option<gsv::Language>>,
        pub encoding_button: OnceCell<(gtk::MenuButton, gtk::Label)>,
        pub language_button: OnceCell<(gtk::MenuButton, gtk::Label)>,
        pub line_button: OnceCell<(gtk::MenuButton, gtk::Label)>,
        pub line_entry: OnceCell<gtk::Entry>,
        pub on_encoding: RefCell<Option<Box<dyn Fn(&gsv::Encoding)>>>,
        pub on_language: RefCell<Option<Box<dyn Fn(Option<&gsv::Language>)>>>,
        pub on_line: RefCell<Option<Box<dyn Fn(usize)>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for StatusBar {
        const NAME: &'static str = "MeldStatusBar";
        type Type = super::StatusBar;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for StatusBar {
        fn constructed(&self) {
            self.parent_constructed();
            let content = gtk::Box::builder()
                .spacing(6)
                .halign(gtk::Align::End)
                .hexpand(true)
                .build();
            content.append(&self.build_encoding());
            content.append(&self.build_language());
            content.append(&self.build_line());
            self.obj().append(&content);
        }
    }

    impl WidgetImpl for StatusBar {}
    impl BoxImpl for StatusBar {}

    impl StatusBar {
        fn build_encoding(&self) -> gtk::MenuButton {
            let bar = self.obj();
            let encodings = gsv::Encoding::all();
            let names: Vec<String> = encodings.iter().map(encoding_label).collect();
            let charsets: Vec<_> = encodings
                .iter()
                .map(|encoding| encoding.charset())
                .collect();
            let popover = list_selector(
                &gettext("Search text encoding…"),
                &names,
                glib::clone!(
                    #[weak]
                    bar,
                    #[upgrade_or_default]
                    move || {
                        let current = bar.imp().encoding.borrow().as_ref()?.charset();
                        charsets.iter().position(|charset| *charset == current)
                    }
                ),
                glib::clone!(
                    #[weak]
                    bar,
                    move |index| {
                        if let Some(handler) = &*bar.imp().on_encoding.borrow() {
                            handler(&encodings[index]);
                        }
                    }
                ),
            );
            let button = menu_button(&popover);
            self.encoding_button.get_or_init(|| button).0.clone()
        }

        fn build_language(&self) -> gtk::MenuButton {
            let bar = self.obj();
            let manager = gsv::LanguageManager::default();
            let ids = manager.language_ids();
            let mut languages: Vec<Option<gsv::Language>> =
                ids.iter().map(|id| manager.language(id)).collect();
            languages.sort_by_key(|language| language_label(language.as_ref()).to_lowercase());
            languages.insert(0, None);
            let names: Vec<String> = languages
                .iter()
                .map(|l| language_label(l.as_ref()))
                .collect();
            let keys = languages.clone();
            let popover = list_selector(
                &gettext("Search highlight mode…"),
                &names,
                glib::clone!(
                    #[weak]
                    bar,
                    #[upgrade_or_default]
                    move || {
                        let current = bar.imp().language.borrow();
                        keys.iter().position(|language| *language == *current)
                    }
                ),
                glib::clone!(
                    #[weak]
                    bar,
                    move |index| {
                        if let Some(handler) = &*bar.imp().on_language.borrow() {
                            handler(languages[index].as_ref());
                        }
                    }
                ),
            );
            let button = menu_button(&popover);
            button.1.set_text(&language_label(None));
            self.language_button.get_or_init(|| button).0.clone()
        }

        fn build_line(&self) -> gtk::MenuButton {
            let bar = self.obj();
            let entry = gtk::Entry::builder()
                .tooltip_text(gettext("Line you want to move the cursor to"))
                .primary_icon_name("go-jump-symbolic")
                .primary_icon_activatable(false)
                .input_purpose(gtk::InputPurpose::Digits)
                .margin_start(6)
                .margin_end(6)
                .margin_top(6)
                .margin_bottom(6)
                .build();
            let popover = gtk::Popover::builder()
                .child(&entry)
                .position(gtk::PositionType::Top)
                .build();
            // 入力時の insert-text は、Entry ではなく内部の Text に対して発生する
            entry
                .delegate()
                .unwrap()
                .connect_insert_text(|entry, text, _| {
                    if !text.chars().all(|c| c.is_ascii_digit()) {
                        glib::signal::signal_stop_emission_by_name(entry, "insert-text");
                    }
                });
            entry.connect_changed(glib::clone!(
                #[weak]
                bar,
                move |entry| {
                    // 表示直後の現在行の設定では、カーソルを移動しない
                    if !entry.is_mapped() {
                        return;
                    }
                    let Ok(line) = entry.text().parse::<usize>() else {
                        return;
                    };
                    if let Some(handler) = &*bar.imp().on_line.borrow() {
                        handler(line.saturating_sub(1));
                    }
                }
            ));
            entry.connect_activate(glib::clone!(
                #[weak]
                popover,
                move |_| popover.popdown()
            ));
            let button = menu_button(&popover);
            // 桁数の変化で他の項目が移動しないように幅を確保する
            button
                .1
                .set_width_chars(position_label(1000, 100).chars().count() as i32 - 2);
            self.line_entry.set(entry).unwrap();
            self.line_button.get_or_init(|| button).0.clone()
        }
    }
}

glib::wrapper! {
    pub struct StatusBar(ObjectSubclass<imp::StatusBar>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

fn menu_button(popover: &gtk::Popover) -> (gtk::MenuButton, gtk::Label) {
    let label = gtk::Label::builder()
        .single_line_mode(true)
        .halign(gtk::Align::Start)
        .xalign(1.0)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    content.append(&label);
    content.append(&gtk::Image::from_icon_name("pan-down-symbolic"));
    let button = gtk::MenuButton::builder()
        .child(&content)
        .popover(popover)
        .has_frame(false)
        .build();
    button.add_css_class("meld-status-menu-button");
    (button, label)
}

fn encoding_label(encoding: &gsv::Encoding) -> String {
    gettext("{name} ({charset})")
        .replace("{name}", &encoding.name())
        .replace("{charset}", &encoding.charset())
}

fn language_label(language: Option<&gsv::Language>) -> String {
    language.map_or_else(|| gettext("Plain Text"), |language| language.name().into())
}

fn position_label(line: usize, column: usize) -> String {
    // Translators: Abbreviation for line, column so that it will fit in the status bar
    gettext("Ln {line}, Col {column}")
        .replace("{line}", &line.to_string())
        .replace("{column}", &column.to_string())
}

impl StatusBar {
    /// line と column は 0 始まり
    pub fn set_position(&self, line: usize, column: usize) {
        let imp = self.imp();
        if let Some((_, label)) = imp.line_button.get() {
            label.set_text(&position_label(line + 1, column + 1));
        }
        if let Some(entry) = imp.line_entry.get().filter(|entry| !entry.is_mapped()) {
            entry.set_text(&(line + 1).to_string());
        }
    }

    pub fn set_encoding(&self, encoding: &gsv::Encoding) {
        if let Some((_, label)) = self.imp().encoding_button.get() {
            label.set_text(&encoding_label(encoding));
        }
        self.imp().encoding.replace(Some(encoding.clone()));
    }

    pub fn set_language(&self, language: Option<&gsv::Language>) {
        if let Some((_, label)) = self.imp().language_button.get() {
            label.set_text(&language_label(language));
        }
        self.imp().language.replace(language.cloned());
    }

    pub fn start_go_to_line(&self) {
        if let Some((button, _)) = self.imp().line_button.get() {
            button.popup();
        }
    }

    pub fn connect_encoding_changed(&self, handler: impl Fn(&gsv::Encoding) + 'static) {
        self.imp().on_encoding.replace(Some(Box::new(handler)));
    }

    pub fn connect_language_changed(&self, handler: impl Fn(Option<&gsv::Language>) + 'static) {
        self.imp().on_language.replace(Some(Box::new(handler)));
    }

    /// 行番号は 0 始まり
    pub fn connect_go_to_line(&self, handler: impl Fn(usize) + 'static) {
        self.imp().on_line.replace(Some(Box::new(handler)));
    }
}
