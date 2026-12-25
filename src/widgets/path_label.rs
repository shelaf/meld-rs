// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2019-2024 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/pathlabel.py を Rust へ移植したもの

use std::cell::{OnceCell, RefCell};

use adw::prelude::*;
use adw::subclass::prelude::*;
use gettextrs::gettext;
use gtk::{gio, glib};

use crate::config::RESOURCE_BASE;
use crate::files;

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::PathLabel)]
    pub struct PathLabel {
        #[property(get, set = Self::set_file, nullable)]
        file: RefCell<Option<gio::File>>,
        /// 表示の基準とする、比較対象に共通の親フォルダ
        #[property(get, set = Self::set_parent_file, nullable)]
        parent_file: RefCell<Option<gio::File>>,
        #[property(get, set = Self::set_custom_label, nullable)]
        custom_label: RefCell<Option<String>>,
        #[property(get, construct_only, nullable)]
        empty_label: RefCell<Option<String>>,
        label: OnceCell<gtk::Label>,
        full_path: OnceCell<gtk::Entry>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for PathLabel {
        const NAME: &'static str = "PathLabel";
        type Type = super::PathLabel;
        type ParentType = adw::Bin;

        fn class_init(class: &mut Self::Class) {
            class.set_css_name("path-label");
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for PathLabel {
        fn constructed(&self) {
            self.parent_constructed();
            let widget = self.obj();
            let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/path-label.ui"));
            let label: gtk::Label = builder.object("label_widget").unwrap();
            label.connect_query_tooltip(|label, _, _, _, tooltip| {
                tooltip.set_text(Some(&label.text()));
                label.layout().is_ellipsized()
            });
            self.label.set(label).unwrap();
            self.full_path
                .set(builder.object("full_path_label").unwrap())
                .unwrap();

            let actions = gio::SimpleActionGroup::new();
            let copy = gio::SimpleAction::new("copy-full-path", None);
            copy.connect_activate(glib::clone!(
                #[weak]
                widget,
                move |_, _| {
                    if let Some(file) = widget.file() {
                        widget.clipboard().set_text(&files::path_or_uri(&file));
                    }
                }
            ));
            actions.add_action(&copy);
            let open = gio::SimpleAction::new("open-folder", None);
            open.connect_activate(glib::clone!(
                #[weak]
                widget,
                move |_, _| {
                    if let Some(file) = widget.file() {
                        files::open_parent(&file, &widget);
                    }
                }
            ));
            actions.add_action(&open);
            widget.insert_action_group("widget", Some(&actions));
            widget.set_child(builder.object::<gtk::MenuButton>("root").as_ref());
            self.update();
        }
    }

    impl WidgetImpl for PathLabel {}
    impl BinImpl for PathLabel {}

    impl PathLabel {
        fn set_file(&self, file: Option<gio::File>) {
            self.file.replace(file);
            self.update();
        }

        fn set_parent_file(&self, parent: Option<gio::File>) {
            self.parent_file.replace(parent);
            self.update();
        }

        fn set_custom_label(&self, label: Option<String>) {
            self.custom_label.replace(label);
            self.update();
        }

        fn update(&self) {
            let (Some(label), Some(full_path)) = (self.label.get(), self.full_path.get()) else {
                return;
            };
            let file = self.file.borrow();
            let custom = self.custom_label.borrow().clone();
            let path = || {
                let file = file.as_ref()?;
                Some(files::display_path(
                    file,
                    self.parent_file.borrow().as_ref(),
                ))
            };
            let text = custom
                .or_else(path)
                .or_else(|| self.empty_label.borrow().clone())
                .unwrap_or_else(|| gettext("Unnamed file"));
            label.set_text(&text);
            full_path.set_text(
                &file
                    .as_ref()
                    .map_or_else(Default::default, |f| f.parse_name()),
            );
        }
    }
}

glib::wrapper! {
    pub struct PathLabel(ObjectSubclass<imp::PathLabel>)
        @extends adw::Bin, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}
