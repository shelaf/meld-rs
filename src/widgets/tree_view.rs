// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2011-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/tree.py の MeldTreeView を Rust へ移植したもの

#![allow(deprecated)]

use std::cell::OnceCell;

use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib, prelude::*};

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::MeldTreeView)]
    pub struct MeldTreeView {
        #[property(name = "context-menu-model", type = Option<gio::MenuModel>, nullable,
            get = |view: &Self| view.menu().menu_model(),
            set = |view: &Self, model: Option<gio::MenuModel>| {
                view.menu().set_menu_model(model.as_ref());
            })]
        menu: OnceCell<gtk::PopoverMenu>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MeldTreeView {
        const NAME: &'static str = "MeldTreeView";
        type Type = super::MeldTreeView;
        type ParentType = gtk::TreeView;
    }

    #[glib::derived_properties]
    impl ObjectImpl for MeldTreeView {
        fn constructed(&self) {
            self.parent_constructed();
            let view = self.obj();
            self.menu().set_parent(&*view);
            let click = gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            click.connect_pressed(|gesture, _, x, y| {
                let view = gesture
                    .widget()
                    .and_downcast::<super::MeldTreeView>()
                    .unwrap();
                if view.imp().popup(x as i32, y as i32) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                }
            });
            view.add_controller(click);
        }

        fn dispose(&self) {
            self.menu().unparent();
        }
    }

    impl WidgetImpl for MeldTreeView {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            self.menu().present();
        }
    }

    impl TreeViewImpl for MeldTreeView {}
    impl ScrollableImpl for MeldTreeView {}

    impl MeldTreeView {
        fn menu(&self) -> &gtk::PopoverMenu {
            self.menu.get_or_init(|| {
                gtk::PopoverMenu::builder()
                    .position(gtk::PositionType::Bottom)
                    .has_arrow(false)
                    .halign(gtk::Align::Start)
                    .build()
            })
        }

        fn popup(&self, x: i32, y: i32) -> bool {
            let view = self.obj();
            view.grab_focus();
            let (bin_x, bin_y) = view.convert_widget_to_bin_window_coords(x, y);
            let Some((Some(path), ..)) = view.path_at_pos(bin_x, bin_y) else {
                return false;
            };
            // 選択済みの行の上で開いた場合は、複数の選択を維持する
            if !view.selection().path_is_selected(&path) {
                view.selection().unselect_all();
                TreeViewExt::set_cursor(&*view, &path, None, false);
            }
            self.menu()
                .set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
            self.menu().popup();
            true
        }
    }
}

glib::wrapper! {
    /// コンテキストメニューを持つ木
    pub struct MeldTreeView(ObjectSubclass<imp::MeldTreeView>)
        @extends gtk::TreeView, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}
