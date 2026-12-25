// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2019-2026 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/chunkmap.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{cairo, glib, prelude::*};

use super::y_for_line;
use crate::matchers::myers::{DiffChunk, Tag};
use crate::style::{self, ChangeColor};

const PADDING: f32 = 2.0;

/// 全体に対する上端と下端の比率。tag が None の場合はエラーを表す
pub type Span = (Option<Tag>, f64, f64);

// gtk::TreeView の後継である ColumnView には、行の座標を取得する手段がない
#[allow(deprecated)]
mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::ChunkMap)]
    pub struct ChunkMap {
        #[property(get, construct_only)]
        adjustment: RefCell<Option<gtk::Adjustment>>,
        #[property(get, construct_only)]
        paired_adjustment_1: RefCell<Option<gtk::Adjustment>>,
        #[property(get, construct_only)]
        paired_adjustment_2: RefCell<Option<gtk::Adjustment>>,
        #[property(get, construct_only, nullable)]
        textview: RefCell<Option<gtk::TextView>>,
        #[property(get, construct_only, nullable)]
        treeview: RefCell<Option<gtk::TreeView>>,
        pub chunks: RefCell<Vec<DiffChunk>>,
        pub rows: RefCell<Option<Box<dyn Fn() -> Vec<Span>>>>,
        dragging: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ChunkMap {
        const NAME: &'static str = "ChunkMap";
        type Type = super::ChunkMap;
        type ParentType = gtk::DrawingArea;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("chunk-map");
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for ChunkMap {
        fn constructed(&self) {
            self.parent_constructed();
            let map = self.obj();
            map.set_draw_func(glib::clone!(
                #[weak]
                map,
                move |_, cr, width, height| {
                    if let Err(e) = map.imp().draw(cr, width as f32, height as f32) {
                        glib::g_warning!("meld", "{e}");
                    }
                }
            ));
            for adjustment in [
                map.adjustment(),
                map.paired_adjustment_1(),
                map.paired_adjustment_2(),
            ] {
                let Some(adjustment) = adjustment else {
                    continue;
                };
                adjustment.connect_changed(glib::clone!(
                    #[weak]
                    map,
                    move |_| map.queue_draw()
                ));
                adjustment.connect_value_changed(glib::clone!(
                    #[weak]
                    map,
                    move |_| map.queue_draw()
                ));
            }

            let click = gtk::GestureClick::new();
            click.connect_pressed(glib::clone!(
                #[weak]
                map,
                move |_, _, _, y| {
                    map.imp().dragging.set(true);
                    map.imp().scroll_to(y, true);
                }
            ));
            click.connect_released(glib::clone!(
                #[weak]
                map,
                move |_, _, _, _| map.imp().dragging.set(false)
            ));
            map.add_controller(click);
            let motion = gtk::EventControllerMotion::new();
            motion.connect_motion(glib::clone!(
                #[weak]
                map,
                move |_, _, y| {
                    if map.imp().dragging.get() {
                        map.imp().scroll_to(y, false);
                    }
                }
            ));
            map.add_controller(motion);
        }
    }

    impl WidgetImpl for ChunkMap {}
    impl DrawingAreaImpl for ChunkMap {}

    impl ChunkMap {
        /// 他のペインより短い内容は、その比率に合わせて短く描画する
        fn height_scale(&self) -> f64 {
            let map = self.obj();
            let upper = |adjustment: Option<gtk::Adjustment>| adjustment.map_or(0.0, |a| a.upper());
            let own = upper(map.adjustment());
            let longest = own
                .max(upper(map.paired_adjustment_1()))
                .max(upper(map.paired_adjustment_2()));
            if longest > 0.0 { own / longest } else { 1.0 }
        }

        fn spans(&self) -> Vec<Span> {
            if let Some(rows) = &*self.rows.borrow() {
                return rows();
            }
            let Some(view) = self.obj().textview() else {
                return Vec::new();
            };
            let total = f64::from(y_for_line(&view, usize::MAX));
            let position = |line| f64::from(y_for_line(&view, line)) / total;
            let chunks = self.chunks.borrow();
            chunks
                .iter()
                .map(|c| (Some(c.tag), position(c.start_a), position(c.end_a)))
                .collect()
        }

        fn draw(&self, cr: &cairo::Context, width: f32, height: f32) -> Result<(), cairo::Error> {
            let map = self.obj();
            let Some(adjustment) = map.adjustment().filter(|a| a.upper() > 0.0) else {
                return Ok(());
            };
            let theme = style::theme();
            // カスタム描画から名前付きの CSS の色を参照する手段がないため、部品の文字色を経由する
            let css_color = |class: &str| {
                let probe = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                probe.add_css_class(class);
                probe.color()
            };
            let text = css_color("meld-chunkmap-text");
            let x = f64::from(PADDING) + 0.5;
            let inner = f64::from(width) - 2.0 * x;
            let height = f64::from(height) * self.height_scale();

            cr.set_line_width(1.0);
            cr.rectangle(x, -0.5, inner, height + 0.5);
            cr.set_source_color(&css_color("meld-chunkmap-base"));
            cr.fill()?;
            for (tag, top, bottom) in self.spans() {
                let ChangeColor { fill, line } = tag.map_or(theme.error, |tag| theme.change(tag));
                let top = (top * height).round() + 0.5;
                let bottom = (bottom * height).round() - 0.5;
                cr.rectangle(x, top, inner, bottom - top);
                cr.set_source_color(&fill);
                cr.fill_preserve()?;
                cr.set_source_color(&line);
                cr.stroke()?;
            }
            cr.rectangle(x, 0.5, inner, height - 1.0);
            cr.set_source_color(&map.color());
            cr.stroke()?;

            let top = adjustment.value() / adjustment.upper();
            let size = adjustment.page_size() / adjustment.upper();
            let padding = f64::from(PADDING);
            cr.rectangle(
                x - padding,
                (height * top).round() + 0.5,
                inner + 2.0 * padding,
                (height * size).round() - 1.0,
            );
            cr.set_source_color(&text.with_alpha(0.2));
            cr.fill_preserve()?;
            cr.set_source_color(&text.with_alpha(0.4));
            cr.stroke()
        }

        fn scroll_to(&self, y: f64, animate: bool) {
            let map = self.obj();
            let Some(adjustment) = map.adjustment() else {
                return;
            };
            let height = f64::from(map.height()) * self.height_scale();
            let location = y / height * (adjustment.upper() - adjustment.lower());
            let centered = location - adjustment.page_size() / 2.0;
            if let Some(view) = map.textview() {
                // 折り返した行では、行の先頭ではなく指定した段へ移動する
                let Some(mut iter) = view.iter_at_location(0, location as i32) else {
                    return;
                };
                if animate {
                    view.scroll_to_iter(&mut iter, 0.0, true, 1.0, 0.5);
                    return;
                }
                let area = view.iter_location(&iter);
                let middle = f64::from(area.height()) / 2.0 - adjustment.page_size() / 2.0;
                adjustment.set_value(f64::from(area.y()) + middle.trunc());
            } else if !animate {
                adjustment.set_value(centered);
            } else if let Some(tree) = map.treeview() {
                tree.scroll_to_point(-1, centered as i32);
            }
        }
    }
}

glib::wrapper! {
    /// 変更の分布と表示中の範囲を縮小して示す
    pub struct ChunkMap(ObjectSubclass<imp::ChunkMap>)
        @extends gtk::DrawingArea, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ChunkMap {
    pub fn set_chunks(&self, chunks: Vec<DiffChunk>) {
        self.imp().chunks.replace(chunks);
        self.queue_draw();
    }

    /// 行単位の一覧を表示する場合に、変更の分布を返す処理を登録する
    pub fn set_rows(&self, rows: impl Fn() -> Vec<Span> + 'static) {
        self.imp().rows.replace(Some(Box::new(rows)));
    }
}
