// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2012-2026 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/style.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{gdk, pango};
use sourceview5 as gsv;

use crate::config;
use crate::matchers::myers::Tag;
use crate::settings::meld_settings;

const BASE_SCHEME: &str = "meld-base";
const DARK_SCHEME: &str = "meld-dark";

#[derive(Default)]
struct Schemes {
    /// ユーザが選択した配色
    user: Option<gsv::StyleScheme>,
    /// Meld 固有の色が user に未定義の場合に参照する配色
    base: Option<gsv::StyleScheme>,
}

thread_local! {
    static SCHEMES: RefCell<Schemes> = RefCell::default();
    static THEME: RefCell<Option<Rc<Theme>>> = const { RefCell::new(None) };
    static FONT_SIZE_OFFSET: Cell<i32> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
pub enum Attribute {
    Foreground,
    Background,
    LineBackground,
}

/// 変更の描画に使用する塗りと枠線の色
#[derive(Clone, Copy)]
pub struct ChangeColor {
    pub fill: gdk::RGBA,
    pub line: gdk::RGBA,
}

#[derive(Clone)]
pub struct Theme {
    insert: ChangeColor,
    replace: ChangeColor,
    conflict: ChangeColor,
    pub error: ChangeColor,
    pub focus_highlight: gdk::RGBA,
    pub current_chunk: gdk::RGBA,
    pub overscroll: gdk::RGBA,
    pub current_line: gdk::RGBA,
    pub syncpoint: gdk::RGBA,
    pub inline: gdk::RGBA,
    pub dimmed: gdk::RGBA,
    pub unknown_text: gdk::RGBA,
    pub insert_text: gdk::RGBA,
    pub replace_text: gdk::RGBA,
    pub delete_text: gdk::RGBA,
    pub conflict_text: gdk::RGBA,
    pub error_text: gdk::RGBA,
}

impl Theme {
    fn load() -> Self {
        let change = |name| ChangeColor {
            fill: lookup(name, Attribute::Background),
            line: lookup(name, Attribute::LineBackground),
        };
        Self {
            insert: change("meld:insert"),
            replace: change("meld:replace"),
            conflict: change("meld:conflict"),
            error: change("meld:error"),
            focus_highlight: lookup("meld:current-line-highlight", Attribute::Foreground),
            current_chunk: lookup("meld:current-chunk-highlight", Attribute::Background),
            overscroll: lookup("meld:overscroll", Attribute::Background),
            current_line: lookup("meld:current-line-highlight", Attribute::Background),
            syncpoint: lookup("meld:syncpoint-outline", Attribute::Foreground),
            inline: lookup("meld:inline", Attribute::Background),
            dimmed: lookup("meld:dimmed", Attribute::Foreground),
            unknown_text: lookup("meld:unknown-text", Attribute::Foreground),
            insert_text: lookup("meld:insert", Attribute::Foreground),
            replace_text: lookup("meld:replace", Attribute::Foreground),
            delete_text: lookup("meld:delete", Attribute::Foreground),
            conflict_text: lookup("meld:conflict", Attribute::Foreground),
            error_text: lookup("meld:error", Attribute::Foreground),
        }
    }

    /// 追加と削除は、どちらのペインから見るかの違いしかないため同じ色とする
    pub fn change(&self, tag: Tag) -> ChangeColor {
        match tag {
            Tag::Replace => self.replace,
            Tag::Conflict => self.conflict,
            Tag::Insert | Tag::Delete | Tag::Equal => self.insert,
        }
    }
}

pub fn lookup(name: &str, attribute: Attribute) -> gdk::RGBA {
    let find = |scheme: &Option<gsv::StyleScheme>| {
        let style = scheme.as_ref()?.style(name)?;
        let color = match attribute {
            Attribute::Foreground => style.foreground(),
            Attribute::Background => style.background(),
            Attribute::LineBackground => style.line_background(),
        }?;
        gdk::RGBA::parse(color.as_str()).ok()
    };
    SCHEMES.with_borrow(|schemes| {
        find(&schemes.user)
            .or_else(|| find(&schemes.base))
            .unwrap_or_else(|| panic!("配色 {name} が同梱の style scheme に存在しない"))
    })
}

/// 明暗の設定に合う派生があればそれを返す
fn adapt_variant(scheme: gsv::StyleScheme) -> gsv::StyleScheme {
    let desired = if adw::StyleManager::default().is_dark() {
        "dark"
    } else {
        "light"
    };
    let Some(variant) = scheme.metadata("variant") else {
        return scheme;
    };
    if variant == desired {
        return scheme;
    }
    scheme
        .metadata(&format!("{desired}-variant"))
        .and_then(|id| gsv::StyleSchemeManager::default().scheme(&id))
        .unwrap_or(scheme)
}

fn is_dark(scheme: &gsv::StyleScheme) -> bool {
    if let Some(variant) = scheme.metadata("variant") {
        return variant == "dark";
    }
    let background = scheme.style("text").and_then(|style| style.background());
    match background.and_then(|color| gdk::RGBA::parse(color.as_str()).ok()) {
        Some(c) => 2.0 * c.red() + 5.0 * c.green() + c.blue() < 4.0,
        None => adw::StyleManager::default().is_dark(),
    }
}

pub fn load_scheme(id: &str) {
    let manager = gsv::StyleSchemeManager::default();
    let styles = config::data_dir().join("styles");
    let styles = styles.to_string_lossy();
    if !manager.search_path().iter().any(|path| *path == *styles) {
        manager.append_search_path(&styles);
    }
    // 設定された配色が削除されている場合は Meld の配色へ切り替える
    let user = manager
        .scheme(id)
        .or_else(|| manager.scheme(BASE_SCHEME))
        .map(adapt_variant);
    let dark = user.as_ref().is_some_and(is_dark);
    let base = manager.scheme(if dark { DARK_SCHEME } else { BASE_SCHEME });
    let is_builtin = user
        .as_ref()
        .is_some_and(|s| [BASE_SCHEME, DARK_SCHEME].contains(&s.id().as_str()));
    let user = if is_builtin { base.clone() } else { user };
    SCHEMES.replace(Schemes { user, base });
    THEME.replace(Some(Rc::new(Theme::load())));
}

pub fn theme() -> Rc<Theme> {
    THEME.with_borrow(|theme| theme.clone().expect("style::load_scheme が未実行"))
}

pub fn scheme() -> Option<gsv::StyleScheme> {
    SCHEMES.with_borrow(|schemes| schemes.user.clone())
}

pub fn alpha_tint(color: gdk::RGBA, alpha: f32) -> gdk::RGBA {
    let tint = |value: f32| alpha + value * (1.0 - alpha);
    gdk::RGBA::new(
        tint(color.red()),
        tint(color.green()),
        tint(color.blue()),
        tint(color.alpha()),
    )
}

pub fn reset_font_zoom() {
    FONT_SIZE_OFFSET.set(0);
}

/// フォントサイズをポイント単位で増減する。None の場合は設定値へ戻す
pub fn update_font_zoom(change: Option<i32>) {
    let current = FONT_SIZE_OFFSET.get();
    let size = meld_settings().font().size() / pango::SCALE;
    let offset = change.map_or(0, |change| current + change).max(1 - size);
    if offset != current {
        FONT_SIZE_OFFSET.set(offset);
        meld_settings().emit_changed("font");
    }
}

/// 等幅フォントの CSS を登録し、設定の変更に追従させる
pub fn init_font_css(display: &gdk::Display) {
    let provider = gtk::CssProvider::new();
    gtk::style_context_add_provider_for_display(
        display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let update = move || {
        let font = meld_settings().font();
        let size = (font.size() / pango::SCALE + FONT_SIZE_OFFSET.get()).max(1);
        let family = font.family().unwrap_or("monospace".into());
        provider.load_from_string(&format!(
            ".meld-monospace-font {{ font-family: \"{family}\"; font-size: {size}pt; }}"
        ));
    };
    update();
    meld_settings().connect_changed(move |key| {
        if key == "font" {
            update();
        }
    });
}
