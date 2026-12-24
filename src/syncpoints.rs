// SPDX-License-Identifier: GPL-2.0-or-later
// Meld の meld/syncpoints.py を Rust へ移植したもの

use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;

use crate::buffer::MeldBuffer;

/// カーソル行で実行できる操作
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncAction {
    Add,
    Move,
    Match,
    Remove,
    Disabled,
}

type Marks = Rc<RefCell<Vec<gtk::TextMark>>>;

/// 全ペインで対応させる行の組。n 番目の組は、各ペインの上から n 番目の同期点からなる
pub struct Syncpoints {
    buffers: Vec<MeldBuffer>,
    marks: Vec<Marks>,
    /// 全ペインの数が最後に一致した時点の組
    matched: RefCell<Vec<Vec<gtk::TextMark>>>,
}

impl Syncpoints {
    pub fn new(buffers: &[MeldBuffer]) -> Self {
        Self {
            buffers: buffers.to_vec(),
            marks: buffers.iter().map(|_| Marks::default()).collect(),
            matched: RefCell::default(),
        }
    }

    /// ペインの同期点。描画のために共有する
    pub fn marks(&self, pane: usize) -> Marks {
        self.marks[pane].clone()
    }

    fn line(&self, pane: usize, mark: &gtk::TextMark) -> usize {
        self.buffers[pane].iter_at_mark(mark).line() as usize
    }

    fn cursor(&self, pane: usize) -> gtk::TextIter {
        let buffer = &self.buffers[pane];
        let mut iter = buffer.iter_at_mark(&buffer.get_insert());
        iter.set_line_offset(0);
        iter
    }

    fn at_cursor(&self, pane: usize) -> Option<gtk::TextMark> {
        let line = self.cursor(pane).line() as usize;
        self.marks[pane]
            .borrow()
            .iter()
            .find(|mark| self.line(pane, mark) == line)
            .cloned()
    }

    fn is_matched(&self, mark: &gtk::TextMark) -> bool {
        self.matched.borrow().iter().flatten().any(|m| m == mark)
    }

    fn update(&self) {
        let sorted: Vec<Vec<gtk::TextMark>> = (0..self.marks.len())
            .map(|pane| {
                self.marks[pane]
                    .borrow_mut()
                    .sort_by_key(|mark| self.line(pane, mark));
                self.marks[pane].borrow().clone()
            })
            .collect();
        let count = sorted[0].len();
        if sorted.iter().all(|marks| marks.len() == count) {
            let groups = (0..count).map(|i| sorted.iter().map(|marks| marks[i].clone()).collect());
            self.matched.replace(groups.collect());
        } else {
            self.matched
                .borrow_mut()
                .retain(|group| group.iter().all(|mark| !mark.is_deleted()));
        }
    }

    pub fn add(&self, pane: usize) {
        let mark = self.buffers[pane].create_mark(None, &self.cursor(pane), true);
        self.marks[pane].borrow_mut().push(mark);
        self.update();
    }

    /// 組になっていない同期点をカーソル行へ移動する
    pub fn move_to_cursor(&self, pane: usize) {
        let unmatched = self.marks[pane]
            .borrow()
            .iter()
            .find(|mark| !self.is_matched(mark))
            .cloned();
        if let Some(mark) = unmatched {
            self.buffers[pane].move_mark(&mark, &self.cursor(pane));
            self.update();
        }
    }

    pub fn remove(&self, pane: usize) {
        if let Some(mark) = self.at_cursor(pane) {
            self.buffers[pane].delete_mark(&mark);
            self.marks[pane].borrow_mut().retain(|m| *m != mark);
            self.update();
        }
    }

    pub fn clear(&self) {
        for (buffer, marks) in self.buffers.iter().zip(&self.marks) {
            for mark in marks.take() {
                buffer.delete_mark(&mark);
            }
        }
        self.update();
    }

    /// 全ペインで対応する行の組
    pub fn lines(&self) -> Vec<Vec<usize>> {
        let resolve = |group: &Vec<gtk::TextMark>| {
            group
                .iter()
                .enumerate()
                .map(|(pane, mark)| self.line(pane, mark))
                .collect()
        };
        self.matched.borrow().iter().map(resolve).collect()
    }

    pub fn action(&self, pane: usize) -> SyncAction {
        let own = self.marks[pane].borrow().len();
        let fewest = self
            .marks
            .iter()
            .map(|marks| marks.borrow().len())
            .min()
            .unwrap_or(0);
        let balanced = self
            .marks
            .iter()
            .all(|marks| marks.borrow().len() == fewest);
        match self.at_cursor(pane) {
            Some(_) if balanced => SyncAction::Remove,
            None if balanced => SyncAction::Add,
            Some(mark) if own > fewest && !self.is_matched(&mark) => SyncAction::Remove,
            Some(_) => SyncAction::Disabled,
            None if own == fewest => SyncAction::Match,
            None => SyncAction::Move,
        }
    }
}
