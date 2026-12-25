// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2011-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/newdifftab.py を Rust へ移植したもの

use std::cell::RefCell;
use std::rc::Rc;

use gettextrs::gettext;
use gtk::{gio, glib, prelude::*};

use crate::config::RESOURCE_BASE;
use crate::doc::{Base, Doc, Event};
use crate::recent::RecentType;

/// 比較の種類ごとの選択ボタンと、選択されたファイル
struct Chooser {
    kind: RecentType,
    toggle: gtk::ToggleButton,
    three_way: Option<gtk::CheckButton>,
    buttons: Vec<gtk::Button>,
    files: RefCell<Vec<Option<gio::File>>>,
}

pub struct NewDiffTab {
    base: Base,
    root: gtk::Box,
    choosers: [Chooser; 3],
    pages: gtk::Notebook,
    blank: gtk::Button,
    compare: gtk::Button,
}

impl Doc for NewDiffTab {
    fn base(&self) -> &Base {
        &self.base
    }

    fn root(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }
}

impl NewDiffTab {
    pub fn new() -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/new-diff-tab.ui"));
        let chooser = |kind, name: &str, count: usize| Chooser {
            kind,
            toggle: builder.object(format!("button_type_{name}")).unwrap(),
            three_way: builder.object(format!("{name}_three_way_checkbutton")),
            buttons: (0..count)
                .map(|i| builder.object(format!("{name}_chooser{i}")).unwrap())
                .collect(),
            files: RefCell::new(vec![None; count]),
        };
        let tab = Rc::new(Self {
            base: Base::default(),
            root: builder.object("root").unwrap(),
            choosers: [
                chooser(RecentType::File, "file", 3),
                chooser(RecentType::Folder, "dir", 3),
                chooser(RecentType::VersionControl, "vc", 1),
            ],
            pages: builder.object("choosers_notebook").unwrap(),
            blank: builder.object("button_new_blank").unwrap(),
            compare: builder.object("button_compare").unwrap(),
        });
        tab.base.set_title(gettext("New comparison"), &[]);

        let group = &tab.choosers[0].toggle;
        for (index, chooser) in tab.choosers.iter().enumerate() {
            if index > 0 {
                chooser.toggle.set_group(Some(group));
            }
            chooser.toggle.connect_toggled(glib::clone!(
                #[weak]
                tab,
                move |toggle| {
                    if toggle.is_active() {
                        tab.pages.set_current_page(Some(index as u32 + 1));
                        // バージョン管理の表示には、対象のフォルダが必要
                        tab.blank
                            .set_sensitive(tab.choosers[index].three_way.is_some());
                        tab.compare.set_sensitive(true);
                    }
                }
            ));
            if let Some(check) = &chooser.three_way {
                check
                    .bind_property("active", &chooser.buttons[2], "sensitive")
                    .build();
            }
            for (position, button) in chooser.buttons.iter().enumerate() {
                button.connect_clicked(glib::clone!(
                    #[weak]
                    tab,
                    move |button| {
                        let button = button.clone();
                        glib::spawn_future_local(async move {
                            tab.choosers[index].select(position, &button).await;
                        });
                    }
                ));
            }
        }
        tab.compare.connect_clicked(glib::clone!(
            #[weak]
            tab,
            move |_| {
                let Some(chooser) = tab.active() else { return };
                let mut files = chooser.files.borrow().clone();
                files.truncate(chooser.panes());
                tab.base.emit(Event::Open(chooser.kind, files));
            }
        ));
        tab.blank.connect_clicked(glib::clone!(
            #[weak]
            tab,
            move |_| {
                if let Some(chooser) = tab.active() {
                    tab.base
                        .emit(Event::Open(chooser.kind, vec![None; chooser.panes()]));
                }
            }
        ));
        tab
    }

    fn active(&self) -> Option<&Chooser> {
        self.choosers
            .iter()
            .find(|chooser| chooser.toggle.is_active())
    }
}

impl Chooser {
    fn panes(&self) -> usize {
        match &self.three_way {
            Some(check) if check.is_active() => 3,
            Some(_) => 2,
            None => 1,
        }
    }

    async fn select(&self, position: usize, button: &gtk::Button) {
        let dialog = gtk::FileDialog::builder()
            .title(button.label().unwrap_or_default())
            .build();
        let known = self.files.borrow()[position].clone();
        let sibling = self
            .files
            .borrow()
            .iter()
            .flatten()
            .next()
            .and_then(|file| file.parent())
            .unwrap_or_else(|| gio::File::for_path(glib::home_dir()));
        match &known {
            Some(file) => dialog.set_initial_file(Some(file)),
            None => dialog.set_initial_folder(Some(&sibling)),
        }
        let window = button.root().and_downcast::<gtk::Window>();
        let selected = if self.kind == RecentType::File {
            dialog.open_future(window.as_ref()).await
        } else {
            dialog.select_folder_future(window.as_ref()).await
        };
        let Ok(file) = selected else { return };
        let name = file
            .basename()
            .map(|name| name.to_string_lossy().into_owned());
        button.set_label(&name.unwrap_or_else(|| file.parse_name().into()));
        self.files.borrow_mut()[position] = Some(file);
    }
}
