// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2007,2008 Colin Walters <walters@verbum.org>
// Copyright (C) 2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/msgarea.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};

use gettextrs::gettext;
use gtk::subclass::prelude::*;
use gtk::{glib, pango, prelude::*};

/// 状況の変化により自動的に消去するメッセージの種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageId {
    Same,
    SlowHighlight,
    Syncpoints,
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MsgArea {
        #[allow(deprecated)]
        pub message: RefCell<Option<gtk::InfoBar>>,
        pub id: Cell<Option<MessageId>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MsgArea {
        const NAME: &'static str = "MsgAreaController";
        type Type = super::MsgArea;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for MsgArea {}
    impl WidgetImpl for MsgArea {}
    impl BoxImpl for MsgArea {}
}

glib::wrapper! {
    /// ペインの上部にメッセージを1件表示する
    pub struct MsgArea(ObjectSubclass<imp::MsgArea>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

fn label(markup: &str, wrap_mode: pango::WrapMode) -> gtk::Label {
    gtk::Label::builder()
        .label(markup)
        .use_markup(true)
        .wrap(true)
        .wrap_mode(wrap_mode)
        .xalign(0.0)
        .selectable(true)
        .hexpand(true)
        .build()
}

#[allow(deprecated)]
impl MsgArea {
    pub fn has_message(&self) -> bool {
        self.imp().message.borrow().is_some()
    }

    pub fn id(&self) -> Option<MessageId> {
        self.imp().id.get()
    }

    pub fn set_id(&self, id: MessageId) {
        self.imp().id.set(Some(id));
    }

    pub fn clear(&self) {
        if let Some(message) = self.imp().message.take() {
            self.remove(&message);
        }
        self.imp().id.set(None);
    }

    /// 表示中のメッセージを置き換える。いずれかのボタンを押すと消去される
    pub fn show(
        &self,
        icon: Option<&str>,
        primary: &str,
        secondary: Option<&str>,
        buttons: &[(&str, gtk::ResponseType)],
        on_response: impl Fn(gtk::ResponseType) + 'static,
    ) {
        self.clear();
        let bar = gtk::InfoBar::builder().hexpand(true).build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if let Some(icon) = icon {
            let image = gtk::Image::from_icon_name(icon);
            image.set_icon_size(gtk::IconSize::Large);
            content.append(&image);
        }
        let texts = gtk::Box::new(gtk::Orientation::Vertical, 6);
        texts.set_valign(gtk::Align::Center);
        let markup = format!("<b>{}</b>", glib::markup_escape_text(primary));
        texts.append(&label(&markup, pango::WrapMode::WordChar));
        if let Some(secondary) = secondary.filter(|text| !text.is_empty()) {
            let markup = format!("<small>{}</small>", glib::markup_escape_text(secondary));
            texts.append(&label(&markup, pango::WrapMode::Word));
        }
        content.append(&texts);
        bar.add_child(&content);

        for (text, response) in buttons {
            let button = bar.add_button(text, *response);
            // 長いボタン名で幅が不足しないように縦へ並べる
            if let Some(area) = button.parent().and_downcast::<gtk::Box>() {
                area.set_orientation(gtk::Orientation::Vertical);
            }
        }
        let area = self.downgrade();
        bar.connect_response(move |_, response| {
            if let Some(area) = area.upgrade() {
                area.clear();
            }
            on_response(response);
        });
        self.prepend(&bar);
        self.imp().message.replace(Some(bar));
    }

    pub fn show_dismissable(&self, icon: &str, primary: &str, secondary: &str) {
        let hide = gettext("Hi_de");
        self.show(
            Some(icon),
            primary,
            Some(secondary),
            &[(&hide, gtk::ResponseType::Close)],
            |_| {},
        );
    }

    /// 操作を実行するボタンと、消去するボタンを表示する
    pub fn show_action(
        &self,
        icon: &str,
        primary: &str,
        secondary: &str,
        action: &str,
        run: impl Fn() + 'static,
    ) {
        let hide = gettext("Hi_de");
        let buttons = [
            (action, gtk::ResponseType::Accept),
            (&*hide, gtk::ResponseType::Close),
        ];
        self.show(
            Some(icon),
            primary,
            Some(secondary),
            &buttons,
            move |response| {
                if response == gtk::ResponseType::Accept {
                    run();
                }
            },
        );
    }
}
