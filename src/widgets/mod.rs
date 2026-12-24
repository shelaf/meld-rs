// SPDX-License-Identifier: GPL-2.0-or-later
pub mod action_gutter;
pub mod chunk_map;
pub mod emblem_renderer;
pub mod file_button;
pub mod find_bar;
pub mod gutter_renderer;
pub mod link_map;
pub mod list_selector;
pub mod msg_area;
pub mod path_label;
pub mod source_map;
pub mod source_view;
pub mod status_bar;
pub mod tree_view;

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gtk::prelude::*;

use crate::matchers::differ::Differ;
use crate::matchers::myers::DiffChunk;

/// 描画部品とファイル比較が共有する比較結果
#[derive(Default)]
pub struct Comparison {
    pub differ: RefCell<Differ>,
    /// カーソルのある変更
    pub current_chunk: Cell<Option<usize>>,
}

/// 1つのペインから見た比較結果
#[derive(Clone)]
pub struct PaneChunks {
    pub comparison: Rc<Comparison>,
    pub pane: usize,
}

impl PaneChunks {
    fn in_lines(&self, lines: Range<usize>) -> Vec<DiffChunk> {
        self.comparison
            .differ
            .borrow()
            .single_changes_in(self.pane, lines)
    }

    fn at_line(&self, line: usize) -> Option<usize> {
        self.comparison
            .differ
            .borrow()
            .locate_chunk(self.pane, line)
            .current
    }

    fn is_current(&self, chunk: &DiffChunk) -> bool {
        let index = self.at_line(chunk.start_a);
        index.is_some() && index == self.comparison.current_chunk.get()
    }
}

/// UI 定義で使用する型を登録する
pub fn init() {
    action_gutter::ActionGutter::ensure_type();
    chunk_map::ChunkMap::ensure_type();
    file_button::FileButton::ensure_type();
    link_map::LinkMap::ensure_type();
    msg_area::MsgArea::ensure_type();
    path_label::PathLabel::ensure_type();
    source_map::MeldSourceMap::ensure_type();
    source_view::MeldSourceView::ensure_type();
    source_view::CommitMessageView::ensure_type();
    status_bar::StatusBar::ensure_type();
    tree_view::MeldTreeView::ensure_type();
}

/// 行の上端の y 座標。行数以上の場合は最終行の下端を返す
pub fn y_for_line(view: &impl IsA<gtk::TextView>, line: usize) -> i32 {
    let buffer = view.buffer();
    match buffer.iter_at_line(line as i32) {
        Some(iter) if line < buffer.line_count() as usize => view.line_yrange(&iter).0,
        _ => {
            let (y, height) = view.line_yrange(&buffer.end_iter());
            y + height
        }
    }
}

pub fn line_for_y(view: &impl IsA<gtk::TextView>, y: i32) -> usize {
    view.line_at_y(y).0.line() as usize
}

/// 表示中の行の範囲。末尾より後ろが表示されている場合は最終行の次までを含む
fn visible_lines(view: &impl IsA<gtk::TextView>) -> Range<usize> {
    let visible = view.visible_rect();
    let bottom = visible.y() + visible.height();
    let past_end = bottom > y_for_line(view, usize::MAX);
    line_for_y(view, visible.y())..line_for_y(view, bottom) + usize::from(past_end)
}
