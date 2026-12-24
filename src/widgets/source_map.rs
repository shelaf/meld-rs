// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2010-2011, 2013-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/sourceview.py の MeldSourceMap を Rust へ移植したもの

use std::cell::Cell;

use gtk::subclass::prelude::*;
use gtk::{glib, graphene};
use sourceview5 as gsv;
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;

use super::source_view::MeldSourceView;
use super::{visible_lines, y_for_line};
use crate::style;

const COMPACT_WIDTH: i32 = 40;

// SAFETY: GtkSourceMap は派生可能な型で、固有の仮想関数を持たない
unsafe impl IsSubclassable<imp::MeldSourceMap> for gsv::Map {}

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::MeldSourceMap)]
    pub struct MeldSourceMap {
        #[property(get, set)]
        compact_view: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MeldSourceMap {
        const NAME: &'static str = "MeldSourceMap";
        type Type = super::MeldSourceMap;
        type ParentType = gsv::Map;
    }

    #[glib::derived_properties]
    impl ObjectImpl for MeldSourceMap {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj()
                .connect_compact_view_notify(|map| map.queue_resize());
        }
    }

    impl WidgetImpl for MeldSourceMap {
        fn measure(&self, orientation: gtk::Orientation, for_size: i32) -> (i32, i32, i32, i32) {
            if self.compact_view.get() && orientation == gtk::Orientation::Horizontal {
                return (COMPACT_WIDTH, COMPACT_WIDTH, -1, -1);
            }
            self.parent_measure(orientation, for_size)
        }
    }

    impl TextViewImpl for MeldSourceMap {
        fn snapshot_layer(&self, layer: gtk::TextViewLayer, snapshot: gtk::Snapshot) {
            if layer == gtk::TextViewLayer::BelowText {
                self.draw_chunks(&snapshot);
            }
            self.parent_snapshot_layer(layer, snapshot);
        }
    }

    impl ViewImpl for MeldSourceMap {}

    impl MeldSourceMap {
        fn draw_chunks(&self, snapshot: &gtk::Snapshot) {
            let map = self.obj();
            let Some(view) = map.view().and_downcast::<MeldSourceView>() else {
                return;
            };
            let Some(chunks) = view.imp().chunks.borrow().clone() else {
                return;
            };
            let theme = style::theme();
            let x = map.visible_rect().x() as f32;
            for chunk in chunks.in_lines(visible_lines(&*map)) {
                let top = y_for_line(&*map, chunk.start_a);
                let height = y_for_line(&*map, chunk.end_a) - top;
                let area = graphene::Rect::new(x, top as f32, map.width() as f32, height as f32);
                snapshot.append_color(&theme.change(chunk.tag).fill, &area);
            }
        }
    }
}

glib::wrapper! {
    pub struct MeldSourceMap(ObjectSubclass<imp::MeldSourceMap>)
        @extends gsv::Map, gsv::View, gtk::TextView, gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}
