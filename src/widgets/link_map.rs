// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/linkmap.py を Rust へ移植したもの

use std::cell::RefCell;
use std::f64::consts::FRAC_PI_2;

use gtk::subclass::prelude::*;
use gtk::{cairo, glib, graphene, prelude::*};

use super::source_view::MeldSourceView;
use super::{PaneChunks, line_for_y, y_for_line};
use crate::style;

/// 対応先が画面外にある変更の角の半径
const RADIUS: f64 = 3.0;

/// 左右のビューと、左側のペインから見た比較結果
type Source = (MeldSourceView, MeldSourceView, PaneChunks, usize);

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct LinkMap {
        pub source: RefCell<Option<Source>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LinkMap {
        const NAME: &'static str = "LinkMap";
        type Type = super::LinkMap;
        type ParentType = gtk::DrawingArea;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("link-map");
        }
    }

    impl ObjectImpl for LinkMap {
        fn constructed(&self) {
            self.parent_constructed();
            let map = self.obj();
            map.set_draw_func(glib::clone!(
                #[weak]
                map,
                move |_, cr, width, height| {
                    if let Err(e) = map.imp().draw(cr, width.into(), height.into()) {
                        glib::g_warning!("meld", "{e}");
                    }
                }
            ));
        }
    }

    impl WidgetImpl for LinkMap {}
    impl DrawingAreaImpl for LinkMap {}

    impl LinkMap {
        fn draw(&self, cr: &cairo::Context, width: f64, height: f64) -> Result<(), cairo::Error> {
            let Some((left, right, chunks, right_pane)) = self.source.borrow().clone() else {
                return Ok(());
            };
            let map = self.obj();
            let theme = style::theme();
            let lines = |view: &MeldSourceView| {
                let top = view.visible_rect().y();
                line_for_y(view, top)..line_for_y(view, top + height as i32)
            };
            // 上部のメッセージにより、ビューの上端は左右で異なることがある
            let offset = |view: &MeldSourceView| {
                let origin = view.compute_point(&*map, &graphene::Point::zero());
                origin.map_or(0.0, |point| f64::from(point.y())) + 1.0
                    - f64::from(view.visible_rect().y())
            };
            let (left_offset, right_offset) = (offset(&left), offset(&right));
            let span = |view: &MeldSourceView, offset: f64, start: usize, end: usize| {
                let top = f64::from(y_for_line(view, start)) + offset;
                let bottom = f64::from(y_for_line(view, end)) + offset;
                // 次の行の上端ではなく、最終行の下端とする
                (top, if bottom == top { bottom } else { bottom - 1.0 })
            };

            cr.set_line_width(1.0);
            let (x0, x1, x2) = (-0.5, width / 2.0, width + 0.5);
            let differ = chunks.comparison.differ.borrow();
            let changes =
                differ.pair_changes_in(chunks.pane, right_pane, lines(&left), lines(&right));
            for chunk in changes {
                let (f0, f1) = span(&left, left_offset, chunk.start_a, chunk.end_a);
                let (t0, t1) = span(&right, right_offset, chunk.start_b, chunk.end_b);
                let hidden = |a: f64, b: f64| (a < 0.0 && b < 0.0) || (a > height && b > height);
                if hidden(t0, t1) {
                    if f0 == f1 {
                        continue;
                    }
                    cr.arc(x0, f0 - 0.5 + RADIUS, RADIUS, -FRAC_PI_2, 0.0);
                    cr.arc(x0, f1 + 0.5 - RADIUS, RADIUS, 0.0, FRAC_PI_2);
                } else if hidden(f0, f1) {
                    if t0 == t1 {
                        continue;
                    }
                    cr.arc_negative(
                        x2,
                        t0 - 0.5 + RADIUS,
                        RADIUS,
                        3.0 * FRAC_PI_2,
                        2.0 * FRAC_PI_2,
                    );
                    cr.arc_negative(x2, t1 + 0.5 - RADIUS, RADIUS, 2.0 * FRAC_PI_2, FRAC_PI_2);
                } else {
                    cr.move_to(x0, f0 - 0.5);
                    cr.curve_to(x1, f0 - 0.5, x1, t0 - 0.5, x2, t0 - 0.5);
                    cr.line_to(x2, t1 + 0.5);
                    cr.curve_to(x1, t1 + 0.5, x1, f1 + 0.5, x0, f1 + 0.5);
                }
                cr.close_path();

                let color = theme.change(chunk.tag);
                cr.set_source_color(&color.fill);
                cr.fill_preserve()?;
                if chunks.is_current(&chunk) {
                    cr.set_source_color(&theme.current_chunk);
                    cr.fill_preserve()?;
                }
                cr.set_source_color(&color.line);
                cr.stroke()?;
            }
            Ok(())
        }
    }
}

glib::wrapper! {
    /// 隣り合うペインの対応する変更を結ぶ
    pub struct LinkMap(ObjectSubclass<imp::LinkMap>)
        @extends gtk::DrawingArea, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LinkMap {
    /// chunks は left のペインを指すこと
    pub fn associate(
        &self,
        left: (&MeldSourceView, PaneChunks),
        right: (&MeldSourceView, PaneChunks),
    ) {
        let (left, right) = match self.direction() {
            gtk::TextDirection::Rtl => (right, left),
            _ => (left, right),
        };
        let right_pane = right.1.pane;
        self.imp()
            .source
            .replace(Some((left.0.clone(), right.0.clone(), left.1, right_pane)));
    }
}
