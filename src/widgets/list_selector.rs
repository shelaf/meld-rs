// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2013 - Ignacio Casal Quinteiro
// Copyright (C) 2015, 2017 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/bufferselectors.py を Rust へ移植したもの

use gtk::{glib, prelude::*};

/// 検索欄付きの一覧から1つを選択するポップオーバー
///
/// current は表示時に選択しておく項目の番号を、on_select は選択された項目の番号を扱う。
pub fn list_selector(
    placeholder: &str,
    items: &[String],
    current: impl Fn() -> Option<usize> + 'static,
    on_select: impl Fn(usize) + 'static,
) -> gtk::Popover {
    let entry = gtk::SearchEntry::builder()
        .placeholder_text(placeholder)
        .build();
    let list = gtk::ListBox::new();
    list.set_activate_on_single_click(true);
    for item in items {
        list.append(&gtk::Label::builder().label(item).xalign(0.0).build());
    }
    let names: Vec<String> = items.iter().map(|item| item.to_lowercase()).collect();
    list.set_filter_func(glib::clone!(
        #[weak]
        entry,
        #[upgrade_or]
        true,
        move |row| names[row.index() as usize].contains(&entry.text().to_lowercase())
    ));
    let scrolled = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 3);
    content.set_size_request(300, 400);
    content.append(&entry);
    content.append(&scrolled);
    let popover = gtk::Popover::builder()
        .child(&content)
        .position(gtk::PositionType::Top)
        .build();

    entry.connect_search_changed(glib::clone!(
        #[weak]
        list,
        move |_| {
            list.invalidate_filter();
            let first = (0..)
                .map_while(|i| list.row_at_index(i))
                .find(|row| row.is_child_visible());
            list.select_row(first.as_ref());
        }
    ));
    entry.connect_activate(glib::clone!(
        #[weak]
        list,
        move |_| {
            if let Some(row) = list.selected_row() {
                row.emit_activate();
            }
        }
    ));
    popover.connect_map(glib::clone!(
        #[weak]
        list,
        #[weak]
        entry,
        move |_| {
            entry.set_text("");
            let row = current().and_then(|index| list.row_at_index(index as i32));
            list.select_row(row.as_ref());
            let Some(row) = row else { return };
            // 行の位置は配置後に確定する
            glib::idle_add_local_once(glib::clone!(
                #[weak]
                scrolled,
                move || {
                    let adjustment = scrolled.vadjustment();
                    if let Some(bounds) = row.compute_bounds(&scrolled) {
                        adjustment.set_value(
                            adjustment.value() + f64::from(bounds.y())
                                - adjustment.page_size() / 2.0,
                        );
                    }
                }
            ));
        }
    ));
    list.connect_row_activated(glib::clone!(
        #[weak]
        popover,
        move |_, row| {
            popover.popdown();
            on_select(row.index() as usize);
        }
    ));
    popover
}
