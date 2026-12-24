// SPDX-License-Identifier: GPL-2.0-or-later
// Meld の meld/ui/filebutton.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gio, glib, prelude::*};

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::FileButton)]
    pub struct FileButton {
        #[property(get, construct_only)]
        pane: Cell<u32>,
        /// ファイルではなくフォルダを選択する
        #[property(get, construct_only)]
        folder: Cell<bool>,
        #[property(get, construct_only)]
        dialog_label: RefCell<String>,
        #[property(get, set, nullable)]
        file: RefCell<Option<gio::File>>,
        pub handler: RefCell<Option<Box<dyn Fn(gio::File)>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FileButton {
        const NAME: &'static str = "MeldFileButton";
        type Type = super::FileButton;
        type ParentType = gtk::Button;
    }

    #[glib::derived_properties]
    impl ObjectImpl for FileButton {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_icon_name(if self.folder.get() {
                "folder-open-symbolic"
            } else {
                "document-open-symbolic"
            });
        }
    }

    impl WidgetImpl for FileButton {}

    impl ButtonImpl for FileButton {
        fn clicked(&self) {
            let button = self.obj().clone();
            glib::spawn_future_local(async move {
                let dialog = gtk::FileDialog::builder()
                    .title(button.dialog_label())
                    .build();
                let window = button.root().and_downcast::<gtk::Window>();
                // キャンセルもエラーとして返されるため、選択された場合のみ処理する
                let selected = if button.folder() {
                    dialog.set_initial_folder(button.file().as_ref());
                    dialog.select_folder_future(window.as_ref()).await
                } else {
                    dialog.set_initial_file(button.file().as_ref());
                    dialog.open_future(window.as_ref()).await
                };
                let Ok(file) = selected else { return };
                if let Some(handler) = &*button.imp().handler.borrow() {
                    handler(file);
                }
            });
        }
    }
}

glib::wrapper! {
    pub struct FileButton(ObjectSubclass<imp::FileButton>)
        @extends gtk::Button, gtk::Widget,
        @implements gtk::Accessible, gtk::Actionable, gtk::Buildable, gtk::ConstraintTarget;
}

impl FileButton {
    pub fn connect_selected(&self, handler: impl Fn(gio::File) + 'static) {
        self.imp().handler.replace(Some(Box::new(handler)));
    }
}
