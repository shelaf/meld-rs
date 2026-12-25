// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2013-2014 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2010 - Jesse van den Kieboom
// Meld の meld/gutterrendererchunk.py を Rust へ移植したもの

use std::cell::{Cell, OnceCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, pango};
use sourceview5 as gsv;
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;

use super::PaneChunks;
use crate::style::{self, alpha_tint};

const XPAD: i32 = 3;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct LineRenderer {
        pub chunks: OnceCell<PaneChunks>,
        /// 幅を決める桁数。行数が少なくても2桁分を確保する
        digits: Cell<usize>,
    }

    impl LineRenderer {
        fn layout(&self, text: &str) -> pango::Layout {
            let layout = self.obj().view().create_pango_layout(Some(text));
            let attributes = pango::AttrList::new();
            attributes.insert(pango::AttrInt::new_weight(pango::Weight::Bold));
            layout.set_attributes(Some(&attributes));
            layout
        }

        fn update_digits(&self, buffer: &impl IsA<gtk::TextBuffer>) {
            let digits = buffer.line_count().to_string().len().max(2);
            if self.digits.replace(digits) != digits {
                self.obj().queue_resize();
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for LineRenderer {
        const NAME: &'static str = "GutterRendererChunkLines";
        type Type = super::LineRenderer;
        type ParentType = gsv::GutterRenderer;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("meld-gutter-line-renderer");
        }
    }

    impl ObjectImpl for LineRenderer {}

    impl WidgetImpl for LineRenderer {
        fn measure(&self, orientation: gtk::Orientation, _for_size: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Vertical {
                return (0, 0, -1, -1);
            }
            let layout = self.layout(&"9".repeat(self.digits.get()));
            let width = layout.size().0 / pango::SCALE + 2 * XPAD;
            (width, width, -1, -1)
        }
    }

    impl GutterRendererImpl for LineRenderer {
        fn change_buffer(&self, _old_buffer: Option<&gsv::Buffer>) {
            let Some(buffer) = self.obj().buffer() else {
                return;
            };
            self.update_digits(&buffer);
            let renderer = self.obj();
            buffer.connect_changed(glib::clone!(
                #[weak]
                renderer,
                move |buffer| renderer.imp().update_digits(buffer)
            ));
            buffer.connect_cursor_position_notify(glib::clone!(
                #[weak]
                renderer,
                move |_| renderer.queue_draw()
            ));
        }

        fn snapshot_line(&self, snapshot: &gtk::Snapshot, lines: &gsv::GutterLines, line: u32) {
            let width = self.obj().width() as f32;
            let (y, height) = lines.line_yrange(line, gsv::GutterRendererAlignmentMode::Cell);
            let (y, height) = (y as f32, height as f32);

            // 枠線の位置は MeldSourceView の背景の描画と一致させる
            if let Some((chunk, current)) = self.chunk_at(line as usize) {
                let theme = style::theme();
                let color = theme.change(chunk.tag);
                let edge = |y| {
                    snapshot.append_color(&color.line, &graphene::Rect::new(0.0, y, width, 1.0))
                };
                let line = line as usize;
                if chunk.start_a == chunk.end_a {
                    edge(y);
                    edge(y + 1.0);
                } else {
                    let fill = if current {
                        alpha_tint(color.fill, theme.current_chunk.alpha())
                    } else {
                        color.fill
                    };
                    snapshot.append_color(&fill, &graphene::Rect::new(0.0, y + 1.0, width, height));
                    if line == chunk.start_a {
                        edge(y);
                    }
                    if line + 1 == chunk.end_a {
                        edge(y + height);
                    }
                }
            }

            // 空のバッファにも1行分の領域が表示されるが、行は存在しない
            if self.obj().buffer().is_some_and(|b| b.char_count() == 0) {
                return;
            }
            let layout = self.layout(&(line + 1).to_string());
            let (text_width, text_height) = layout.pixel_size();
            let (y, height) = lines.line_yrange(line, gsv::GutterRendererAlignmentMode::First);
            let color = lines
                .is_cursor(line)
                .then(|| self.cursor_line_color())
                .flatten()
                .unwrap_or_else(|| self.obj().color());
            let position = graphene::Point::new(
                width - (text_width + XPAD) as f32,
                y as f32 + (height - text_height) as f32 / 2.0,
            );
            snapshot.save();
            snapshot.translate(&position);
            snapshot.append_layout(&layout, &color);
            snapshot.restore();
        }
    }

    impl LineRenderer {
        /// 配色で定義されている場合の、カーソルがある行の番号の色
        fn cursor_line_color(&self) -> Option<gdk::RGBA> {
            let scheme = self.obj().buffer()?.style_scheme()?;
            let color = scheme.style("current-line-number")?.foreground()?;
            gdk::RGBA::parse(color.as_str()).ok()
        }

        fn chunk_at(&self, line: usize) -> Option<(crate::matchers::myers::DiffChunk, bool)> {
            let chunks = self.chunks.get()?;
            let index = chunks.at_line(line)?;
            let differ = chunks.comparison.differ.borrow();
            // 3ペインの中央では、左側との差分を優先して表示する
            let chunk = differ.get_chunk(index, chunks.pane, None)?;
            Some((chunk, chunks.comparison.current_chunk.get() == Some(index)))
        }
    }
}

glib::wrapper! {
    /// 変更の背景色を付けて行番号を表示する
    pub struct LineRenderer(ObjectSubclass<imp::LineRenderer>)
        @extends gsv::GutterRenderer, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl LineRenderer {
    pub fn new(chunks: PaneChunks) -> Self {
        let renderer: Self = glib::Object::new();
        // 折り返した行では、最初の段に番号を表示する
        renderer.set_alignment_mode(gsv::GutterRendererAlignmentMode::First);
        let _ = renderer.imp().chunks.set(chunks);
        renderer
    }
}
