// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/settings.py を Rust へ移植したもの

use std::cell::{OnceCell, RefCell};

use gtk::glib::subclass::Signal;
use gtk::subclass::prelude::*;
use gtk::{gio, glib, pango, prelude::*};

use crate::config;
use crate::filters::{FilterEntry, FilterType};
use crate::style;

const SCHEMA_ID: &str = "org.gnome.meld";

mod imp {
    use std::sync::LazyLock;

    use super::*;

    #[derive(Default)]
    pub struct MeldSettings {
        pub file_filters: RefCell<Vec<FilterEntry>>,
        pub text_filters: RefCell<Vec<FilterEntry>>,
        pub font: RefCell<pango::FontDescription>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MeldSettings {
        const NAME: &'static str = "MeldSettings";
        type Type = super::MeldSettings;
    }

    impl ObjectImpl for MeldSettings {
        fn signals() -> &'static [Signal] {
            static SIGNALS: LazyLock<Vec<Signal>> = LazyLock::new(|| {
                vec![
                    Signal::builder("file-filters-changed").build(),
                    Signal::builder("text-filters-changed").build(),
                    Signal::builder("changed")
                        .param_types([String::static_type()])
                        .build(),
                ]
            });
            &SIGNALS
        }
    }
}

glib::wrapper! {
    /// GSettings の値をそのままプロパティへ結び付けられない設定を扱う
    pub struct MeldSettings(ObjectSubclass<imp::MeldSettings>);
}

thread_local! {
    static SETTINGS: OnceCell<gio::Settings> = const { OnceCell::new() };
    static MELD_SETTINGS: OnceCell<MeldSettings> = const { OnceCell::new() };
}

pub fn load_schema(id: &str) -> gio::Settings {
    // インストール済みの Meld の版が異なるとキーが不足するため、同梱のスキーマを使用する
    let source = gio::SettingsSchemaSource::from_directory(
        config::data_dir(),
        gio::SettingsSchemaSource::default().as_ref(),
        false,
    )
    .expect("同梱の GSettings スキーマを読み込めない");
    let schema = source
        .lookup(id, false)
        .expect("GSettings スキーマが存在しない");
    gio::Settings::new_full(&schema, None::<&gio::SettingsBackend>, None)
}

/// 表示する状態の選択を、次回以降の比較へ引き継ぐ
pub fn save_filters<'a>(key: &str, active: impl Iterator<Item = &'a str>) {
    if let Err(e) = settings().set_strv(key, active.collect::<Vec<_>>()) {
        glib::g_warning!("meld", "{key}: {e}");
    }
}

/// 起動時に1回だけ実行する
pub fn init() {
    SETTINGS.with(|cell| cell.get_or_init(|| load_schema(SCHEMA_ID)).clone());
    let meld: MeldSettings = glib::Object::new();
    for key in [
        "filename-filters",
        "text-filters",
        "use-system-font",
        "style-variant",
        "style-scheme",
    ] {
        meld.on_changed(key);
    }
    let weak = meld.downgrade();
    settings().connect_changed(None, move |_, key| {
        if let Some(meld) = weak.upgrade() {
            meld.on_changed(key);
        }
    });
    let manager = adw::StyleManager::default();
    let weak = meld.downgrade();
    manager.connect_dark_notify(move |_| {
        if let Some(meld) = weak.upgrade() {
            meld.on_changed("style-scheme");
        }
    });
    let weak = meld.downgrade();
    manager.connect_monospace_font_name_notify(move |_| {
        if let Some(meld) = weak.upgrade() {
            meld.on_changed("use-system-font");
        }
    });
    MELD_SETTINGS.with(|cell| cell.get_or_init(|| meld).clone());
}

pub fn settings() -> gio::Settings {
    SETTINGS.with(|cell| cell.get().expect("settings::init が未実行").clone())
}

pub fn meld_settings() -> MeldSettings {
    MELD_SETTINGS.with(|cell| cell.get().expect("settings::init が未実行").clone())
}

/// 設定とプロパティを双方向に結び付ける
pub fn bind(object: &impl IsA<glib::Object>, bindings: &[(&str, &str)]) {
    for (key, property) in bindings {
        settings()
            .bind(key, object, property)
            .flags(gio::SettingsBindFlags::NO_SENSITIVITY)
            .build();
    }
}

/// 設定の変更のみをプロパティへ反映する。表示中の一時的な切り替えは保存しない
pub fn bind_view(object: &impl IsA<glib::Object>, bindings: &[(&str, &str)]) {
    let flags = gio::SettingsBindFlags::GET | gio::SettingsBindFlags::NO_SENSITIVITY;
    for (key, property) in bindings {
        settings().bind(key, object, property).flags(flags).build();
    }
}

fn load_filters(key: &str, filter_type: FilterType) -> Vec<FilterEntry> {
    let filters: Vec<(String, bool, String)> = settings().get(key);
    filters
        .iter()
        .map(|(label, active, pattern)| FilterEntry::new(label, *active, pattern, filter_type))
        .collect()
}

fn current_font() -> pango::FontDescription {
    let font = if settings().boolean("use-system-font") {
        adw::StyleManager::default().monospace_font_name()
    } else {
        settings().string("custom-font")
    };
    pango::FontDescription::from_string(if font.is_empty() {
        "monospace 11"
    } else {
        &font
    })
}

impl MeldSettings {
    fn on_changed(&self, key: &str) {
        let imp = self.imp();
        match key {
            "filename-filters" => {
                imp.file_filters
                    .replace(load_filters(key, FilterType::Shell));
                self.emit_by_name::<()>("file-filters-changed", &[]);
            }
            "text-filters" => {
                imp.text_filters
                    .replace(load_filters(key, FilterType::Regex));
                self.emit_by_name::<()>("text-filters-changed", &[]);
            }
            "use-system-font" | "custom-font" => {
                imp.font.replace(current_font());
                style::reset_font_zoom();
                self.emit_changed("font");
            }
            "style-scheme" => {
                style::load_scheme(&settings().string(key));
                self.emit_changed(key);
            }
            "style-variant" => {
                let scheme = match settings().enum_(key) {
                    1 => adw::ColorScheme::ForceLight,
                    4 => adw::ColorScheme::ForceDark,
                    _ => adw::ColorScheme::Default,
                };
                adw::StyleManager::default().set_color_scheme(scheme);
            }
            _ => {}
        }
    }

    pub fn emit_changed(&self, key: &str) {
        self.emit_by_name::<()>("changed", &[&key]);
    }

    /// "font" または "style-scheme" の変更を通知する
    pub fn connect_changed(&self, callback: impl Fn(&str) + 'static) -> glib::SignalHandlerId {
        self.connect_closure(
            "changed",
            false,
            glib::closure_local!(move |_: MeldSettings, key: String| callback(&key)),
        )
    }

    pub fn file_filters(&self) -> Vec<FilterEntry> {
        self.imp().file_filters.borrow().clone()
    }

    pub fn text_filters(&self) -> Vec<FilterEntry> {
        self.imp().text_filters.borrow().clone()
    }

    pub fn font(&self) -> pango::FontDescription {
        self.imp().font.borrow().clone()
    }
}
