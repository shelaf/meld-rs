// SPDX-License-Identifier: GPL-2.0-or-later
use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gio, glib};

pub fn error(parent: &impl IsA<gtk::Widget>, primary: &str, secondary: &str) {
    let window = parent.root().and_downcast::<gtk::Window>();
    gtk::AlertDialog::builder()
        .message(primary)
        .detail(secondary)
        .build()
        .show(window.as_ref());
}

/// 実行するかどうかを確認する
pub async fn confirm(
    parent: &impl IsA<gtk::Widget>,
    primary: &str,
    secondary: &str,
    action: &str,
    destructive: bool,
) -> bool {
    let dialog = adw::AlertDialog::new(Some(primary), Some(secondary));
    dialog.add_response(
        "cancel",
        &gettext(if destructive { "_Cancel" } else { "Cancel" }),
    );
    dialog.add_response("accept", action);
    if destructive {
        dialog.set_response_appearance("accept", adw::ResponseAppearance::Destructive);
        dialog.set_default_response(Some("cancel"));
    } else {
        dialog.set_default_response(Some("accept"));
    }
    dialog.set_close_response("cancel");
    dialog.choose_future(Some(parent)).await == "accept"
}

pub async fn save_as(title: &str, widget: &impl IsA<gtk::Widget>) -> Option<gio::File> {
    let window = widget.root().and_downcast::<gtk::Window>();
    let dialog = gtk::FileDialog::builder().title(title).build();
    // キャンセルもエラーとして返されるため、区別せずに None とする
    dialog.save_future(window.as_ref()).await.ok()
}

pub fn markup_lines(lines: &[String]) -> String {
    glib::markup_escape_text(&lines.join("\n")).into()
}
