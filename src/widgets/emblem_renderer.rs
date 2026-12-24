// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010, 2012-2026 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/emblemcellrenderer.py を Rust へ移植したもの

// CellRendererPixbuf では、行ごとにアイコンの色を指定できない
#![allow(deprecated)]

use std::cell::{Cell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, prelude::*};

const ICON_SIZE: i32 = 16;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct EmblemRenderer {
        pub icon: RefCell<Option<&'static str>>,
        pub tint: Cell<Option<gdk::RGBA>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for EmblemRenderer {
        const NAME: &'static str = "EmblemCellRenderer";
        type Type = super::EmblemRenderer;
        type ParentType = gtk::CellRenderer;
    }

    impl ObjectImpl for EmblemRenderer {}

    impl CellRendererImpl for EmblemRenderer {
        fn preferred_width<P: IsA<gtk::Widget>>(&self, _widget: &P) -> (i32, i32) {
            (ICON_SIZE, ICON_SIZE)
        }

        fn preferred_height<P: IsA<gtk::Widget>>(&self, _widget: &P) -> (i32, i32) {
            (ICON_SIZE, ICON_SIZE)
        }

        fn snapshot<P: IsA<gtk::Widget>>(
            &self,
            snapshot: &gtk::Snapshot,
            widget: &P,
            _background_area: &gdk::Rectangle,
            area: &gdk::Rectangle,
            _flags: gtk::CellRendererState,
        ) {
            let Some(name) = *self.icon.borrow() else {
                return;
            };
            let size = area.width().min(area.height());
            // 検索済みのアイコンは GTK が保持するため、ここではキャッシュしない
            let icon = gtk::IconTheme::for_display(&widget.display()).lookup_icon(
                name,
                &[],
                size,
                widget.scale_factor(),
                widget.direction(),
                gtk::IconLookupFlags::empty(),
            );
            let color = self.tint.get().unwrap_or_else(|| widget.color());
            snapshot.save();
            let y = area.y() + (area.height() - size) / 2;
            snapshot.translate(&graphene::Point::new(area.x() as f32, y as f32));
            icon.snapshot_symbolic(snapshot, size.into(), size.into(), &[color]);
            snapshot.restore();
        }
    }
}

glib::wrapper! {
    /// 比較の状態を示す色でアイコンを描画する
    pub struct EmblemRenderer(ObjectSubclass<imp::EmblemRenderer>)
        @extends gtk::CellRenderer;
}

impl Default for EmblemRenderer {
    fn default() -> Self {
        glib::Object::new()
    }
}

impl EmblemRenderer {
    pub fn set_icon(&self, name: Option<&'static str>, tint: Option<gdk::RGBA>) {
        self.imp().icon.replace(name);
        self.imp().tint.set(tint);
    }
}
