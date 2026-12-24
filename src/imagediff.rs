// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2023 Martin van Zijl <martin.vanzijl@gmail.com>
// Meld の meld/imagediff.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gettextrs::gettext;
use gtk::{gdk, gdk_pixbuf, gio, glib, prelude::*};

use crate::config::RESOURCE_BASE;
use crate::doc::{Base, Doc};
use crate::files;
use crate::misc::shorten_names;
use crate::recent::RecentType;

pub struct ImageDiff {
    base: Base,
    root: gtk::Box,
    files: Vec<Option<gio::File>>,
    pictures: Vec<gtk::Picture>,
    custom_label: RefCell<Option<Vec<String>>>,
    pane: Cell<usize>,
}

fn is_image(file: &gio::File) -> bool {
    let attribute = gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE;
    let info = file.query_info(
        attribute,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    );
    let Some(content_type) = info.ok().and_then(|info| info.content_type()) else {
        return false;
    };
    let formats = gdk_pixbuf::Pixbuf::formats();
    formats
        .iter()
        .flat_map(|format| format.mime_types())
        .any(|mime| mime == content_type)
}

/// すべてのペインが空の場合は、テキストとして比較する
pub fn files_are_images(files: &[Option<gio::File>]) -> bool {
    files.iter().any(Option::is_some) && files.iter().flatten().all(is_image)
}

impl Doc for ImageDiff {
    fn base(&self) -> &Base {
        &self.base
    }

    fn root(&self) -> gtk::Widget {
        self.root.clone().upcast()
    }

    fn comparison(&self) -> Option<(RecentType, Vec<gio::File>)> {
        let files = self.files.iter().cloned().collect::<Option<_>>()?;
        Some((RecentType::File, files))
    }

    fn set_labels(&self, labels: &[String]) {
        self.custom_label.replace(Some(labels.to_vec()));
        self.update_title();
    }

    fn on_selected(&self) {
        self.pictures[self.pane.get()].grab_focus();
    }
}

impl ImageDiff {
    pub fn new(files: Vec<Option<gio::File>>) -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/imagediff.ui"));
        for pane in files.len()..3 {
            let window: gtk::Widget = builder.object(format!("scroll_window{pane}")).unwrap();
            window.set_visible(false);
        }
        let pictures = (0..files.len())
            .map(|i| builder.object(format!("image_main{i}")).unwrap())
            .collect();
        let diff = Rc::new(Self {
            base: Base::default(),
            root: builder.object("root").unwrap(),
            files,
            pictures,
            custom_label: RefCell::default(),
            pane: Cell::default(),
        });
        let actions: [(&str, fn(&Self, &gio::File)); 3] = [
            ("copy-full-path", |d, file| {
                d.root.clipboard().set_text(&files::path_or_uri(file))
            }),
            ("open-external", |d, file| {
                files::open_external(file, 0, &d.root)
            }),
            ("open-folder", |d, file| files::open_parent(file, &d.root)),
        ];
        for (name, run) in actions {
            diff.base.add_action(
                name,
                glib::clone!(
                    #[weak]
                    diff,
                    move || {
                        if let Some(file) = &diff.files[diff.pane.get()] {
                            run(&diff, file);
                        }
                    }
                ),
            );
        }
        for (pane, picture) in diff.pictures.iter().enumerate() {
            picture.set_file(diff.files[pane].as_ref());
            let focus = gtk::EventControllerFocus::new();
            focus.connect_enter(glib::clone!(
                #[weak]
                diff,
                move |_| diff.pane.set(pane)
            ));
            picture.add_controller(focus);

            let menu: gtk::PopoverMenu = builder
                .object(format!("image_context_popover{pane}"))
                .unwrap();
            let click = gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .build();
            click.connect_pressed(glib::clone!(
                #[weak]
                picture,
                move |_, _, x, y| {
                    picture.grab_focus();
                    menu.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                    menu.popup();
                }
            ));
            picture.add_controller(click);
        }
        diff.update_title();
        diff
    }

    fn update_title(&self) {
        let mut names: Vec<String> = self
            .files
            .iter()
            .flatten()
            .map(files::path_or_uri)
            .collect();
        let title = match &*self.custom_label.borrow() {
            Some(labels) => labels.join(" — "),
            None => shorten_names(&names).join(" — "),
        };
        names.insert(0, gettext("File comparison:"));
        self.base.set_title(title, &names);
    }
}
