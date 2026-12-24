// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/meldbuffer.py を Rust へ移植したもの

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use fancy_regex::Regex;
use gtk::glib;
use gtk::subclass::prelude::*;
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;

use crate::matchers::differ::LineSource;
use crate::misc::{filter_ranges, remove_ranges};
use crate::undo::EditKind;

/// 適用済みの編集。offset は文字単位
pub struct BufferEdit<'a> {
    pub kind: EditKind,
    pub offset: usize,
    pub text: &'a str,
    pub start_line: usize,
    /// content_lines の増減
    pub line_delta: isize,
}

type LineCache = Vec<Option<Arc<str>>>;
type EditHook = Rc<dyn Fn(&MeldBuffer, &BufferEdit)>;
type ActionHook = Rc<dyn Fn(&MeldBuffer, bool)>;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct MeldBuffer {
        /// フィルタ適用前の行
        pub raw: RefCell<LineCache>,
        /// フィルタ適用後の行
        pub filtered: RefCell<LineCache>,
        pub filters: RefCell<Vec<Regex>>,
        pub edit_hook: RefCell<Option<EditHook>>,
        pub action_hook: RefCell<Option<ActionHook>>,
    }

    impl MeldBuffer {
        fn invalidate(&self, lines: Range<usize>, count: usize) {
            for cache in [&self.raw, &self.filtered] {
                cache
                    .borrow_mut()
                    .splice(lines.clone(), std::iter::repeat_n(None, count));
            }
        }

        fn notify_edit(&self, edit: &BufferEdit) {
            // hook の中で再びバッファが編集されるため、借用したまま実行しない
            let hook = self.edit_hook.borrow().clone();
            if let Some(hook) = hook {
                hook(&self.obj(), edit);
            }
        }

        fn notify_action(&self, begin: bool) {
            let hook = self.action_hook.borrow().clone();
            if let Some(hook) = hook {
                hook(&self.obj(), begin);
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MeldBuffer {
        const NAME: &'static str = "MeldBuffer";
        type Type = super::MeldBuffer;
        type ParentType = sourceview5::Buffer;
    }

    impl ObjectImpl for MeldBuffer {
        fn constructed(&self) {
            self.parent_constructed();
            // 複数ペインを横断する履歴を別に持つため、GTK 標準の undo は無効にする
            self.obj().set_enable_undo(false);
            self.invalidate(0..0, 1);
        }
    }

    impl TextBufferImpl for MeldBuffer {
        fn begin_user_action(&self) {
            self.parent_begin_user_action();
            self.notify_action(true);
        }

        fn end_user_action(&self) {
            self.parent_end_user_action();
            self.notify_action(false);
        }

        fn insert_text(&self, iter: &mut gtk::TextIter, new_text: &str) {
            let offset = iter.offset() as usize;
            let start_line = iter.line() as usize;
            let old_count = self.obj().content_lines();
            self.parent_insert_text(iter, new_text);
            let inserted = iter.line() as usize - start_line;
            self.invalidate(start_line..start_line + 1, inserted + 1);
            self.notify_edit(&BufferEdit {
                kind: EditKind::Insert,
                offset,
                text: new_text,
                start_line,
                line_delta: self.obj().content_lines() as isize - old_count as isize,
            });
        }

        fn delete_range(&self, start: &mut gtk::TextIter, end: &mut gtk::TextIter) {
            let offset = start.offset() as usize;
            let text = self.obj().text(start, end, false);
            let (start_line, end_line) = (start.line() as usize, end.line() as usize);
            let old_count = self.obj().content_lines();
            self.parent_delete_range(start, end);
            self.invalidate(start_line..end_line + 1, 1);
            self.notify_edit(&BufferEdit {
                kind: EditKind::Delete,
                offset,
                text: &text,
                start_line,
                line_delta: self.obj().content_lines() as isize - old_count as isize,
            });
        }
    }

    impl BufferImpl for MeldBuffer {}
}

glib::wrapper! {
    pub struct MeldBuffer(ObjectSubclass<imp::MeldBuffer>)
        @extends sourceview5::Buffer, gtk::TextBuffer;
}

impl Default for MeldBuffer {
    fn default() -> Self {
        let buffer: Self = glib::Object::new();
        let inline = sourceview5::Tag::new(Some("inline"));
        inline.set_draw_spaces(true);
        buffer.tag_table().add(&inline);
        buffer.tag_table().add(&gtk::TextTag::new(Some("dimmed")));
        buffer
    }
}

impl MeldBuffer {
    /// 編集の適用後に実行する処理を登録する
    pub fn set_edit_hook(&self, hook: impl Fn(&Self, &BufferEdit) + 'static) {
        self.imp().edit_hook.replace(Some(Rc::new(hook)));
    }

    /// 一連の編集の開始(true)と終了(false)に実行する処理を登録する
    pub fn set_action_hook(&self, hook: impl Fn(&Self, bool) + 'static) {
        self.imp().action_hook.replace(Some(Rc::new(hook)));
    }

    pub fn set_filters(&self, filters: Vec<Regex>) {
        self.imp().filters.replace(filters);
        self.imp().filtered.borrow_mut().fill(None);
    }

    /// 比較に使用する行数。line_count は空の場合も1を返すため、存在しないファイルが空行と一致する
    pub fn content_lines(&self) -> usize {
        if self.char_count() == 0 {
            return 0;
        }
        self.line_count() as usize
    }

    /// line が行数以上の場合は末尾を返す。iter_at_line は最終行の先頭を返すため使用できない
    pub fn iter_at_line_or_eof(&self, line: usize) -> gtk::TextIter {
        if line >= self.line_count() as usize {
            return self.end_iter();
        }
        self.iter_at_line(line as i32)
            .unwrap_or_else(|| self.end_iter())
    }

    /// line の直前へ挿入し、挿入後の末尾を返す。末尾より後ろの場合は改行を補う
    pub fn insert_at_line(&self, line: usize, text: &str) -> gtk::TextIter {
        let mut iter = self.iter_at_line_or_eof(line);
        if line >= self.line_count() as usize {
            self.insert(&mut iter, &format!("\n{text}"));
        } else {
            self.insert(&mut iter, text);
        }
        iter
    }

    fn line_bounds(&self, line: usize) -> (gtk::TextIter, gtk::TextIter) {
        let start = self.iter_at_line_or_eof(line);
        let mut end = start;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        (start, end)
    }

    fn raw_line(&self, line: usize) -> Arc<str> {
        let (start, end) = self.line_bounds(line);
        self.text(&start, &end, false).as_str().into()
    }

    fn filtered_line(&self, line: usize) -> Arc<str> {
        let (start, end) = self.line_bounds(line);
        let text = self.text(&start, &end, false);
        self.remove_tag_by_name("dimmed", &start, &end);
        let ranges = filter_ranges(&text, self.imp().filters.borrow().iter());
        for &(from, to) in &ranges {
            let at = |bytes: usize| {
                let mut iter = start;
                iter.forward_chars(text[..bytes].chars().count() as i32);
                iter
            };
            self.apply_tag_by_name("dimmed", &at(from), &at(to));
        }
        // 1行単位で適用するため、改行が除去されることはない
        remove_ranges(&text, &ranges).map_or(text.as_str().into(), Arc::from)
    }

    fn cached_lines(
        &self,
        cache: &RefCell<LineCache>,
        range: Range<usize>,
        read: impl Fn(usize) -> Arc<str>,
    ) -> Vec<Arc<str>> {
        let count = self.content_lines();
        (range.start.min(count)..range.end.min(count))
            .map(|line| {
                if let Some(text) = &cache.borrow()[line] {
                    return text.clone();
                }
                let text = read(line);
                cache.borrow_mut()[line] = Some(text.clone());
                text
            })
            .collect()
    }
}

/// フィルタ適用前の行。マージ結果の生成に使用する
pub struct RawLines(pub MeldBuffer);

/// フィルタ適用後の行。比較に使用する
pub struct FilteredLines(pub MeldBuffer);

impl LineSource for RawLines {
    fn line_count(&self) -> usize {
        self.0.content_lines()
    }

    fn lines(&self, range: Range<usize>) -> Vec<Arc<str>> {
        self.0
            .cached_lines(&self.0.imp().raw, range, |line| self.0.raw_line(line))
    }
}

impl LineSource for FilteredLines {
    fn line_count(&self) -> usize {
        self.0.content_lines()
    }

    fn lines(&self, range: Range<usize>) -> Vec<Arc<str>> {
        self.0.cached_lines(&self.0.imp().filtered, range, |line| {
            self.0.filtered_line(line)
        })
    }
}
