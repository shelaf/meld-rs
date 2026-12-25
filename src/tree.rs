// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2011-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2011-2016 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/tree.py と meld/treehelpers.py を Rust へ移植したもの

// gtk::ColumnView には、複数の木の展開状態と行の位置を同期する手段がない
#![allow(deprecated)]

use std::path::{Path, PathBuf};
use std::rc::Rc;

use gtk::{gdk, glib, pango, prelude::*};

use crate::style;
use crate::widgets::emblem_renderer::EmblemRenderer;
use crate::widgets::tree_view::MeldTreeView;

/// ファイルの状態。Bazaar では、大きい方を優先する
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileState {
    Ignored,
    /// バージョン管理の対象外
    Unversioned,
    #[default]
    Normal,
    /// フィルタを適用した場合にのみ同一
    NoChange,
    Error,
    Empty,
    New,
    Modified,
    Renamed,
    Conflict,
    Removed,
    Missing,
    NonExist,
    Scanning,
}

impl FileState {
    pub fn is_change(self) -> bool {
        !matches!(self, Self::Normal | Self::NoChange | Self::Empty)
    }

    fn color(self) -> Option<gdk::RGBA> {
        let theme = style::theme();
        match self {
            Self::Normal | Self::NoChange | Self::Scanning => None,
            Self::Ignored | Self::Unversioned | Self::Empty | Self::NonExist => {
                Some(theme.unknown_text)
            }
            Self::Error => Some(theme.error_text),
            Self::New => Some(theme.insert_text),
            Self::Modified | Self::Renamed => Some(theme.replace_text),
            Self::Conflict => Some(theme.conflict_text),
            Self::Removed | Self::Missing => Some(theme.delete_text),
        }
    }

    fn icon_color(self) -> Option<gdk::RGBA> {
        let is_plain = matches!(self, Self::Ignored | Self::Unversioned | Self::Error);
        self.color().filter(|_| !is_plain)
    }

    fn is_italic(self) -> bool {
        matches!(self, Self::NoChange | Self::Empty | Self::Scanning)
    }

    fn is_bold(self) -> bool {
        matches!(
            self,
            Self::Error
                | Self::New
                | Self::Modified
                | Self::Conflict
                | Self::Removed
                | Self::Missing
        )
    }

    fn is_struck(self) -> bool {
        matches!(self, Self::Removed | Self::Missing | Self::NonExist)
    }

    fn icon(self, is_dir: bool) -> Option<&'static str> {
        match self {
            Self::Error if is_dir => None,
            Self::Error => Some("dialog-warning-symbolic"),
            Self::Empty => None,
            _ if is_dir => Some("folder-symbolic"),
            Self::Missing | Self::NonExist => None,
            _ => Some("text-x-generic-symbolic"),
        }
    }
}

/// 1つのペインの1行に表示する内容
#[derive(Clone, Debug, Default)]
pub struct Item {
    pub path: Option<PathBuf>,
    pub state: FileState,
    /// Pango マークアップ
    pub text: String,
    /// 状態から決まるアイコンの代わりに表示するもの
    pub icon: Option<&'static str>,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub mtime: Option<i64>,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Row {
    pub items: Vec<Item>,
    /// バージョン管理の表示に使用する Pango マークアップ
    pub location: String,
    pub status: String,
    pub extra: String,
}

impl Item {
    /// ファイル名と状態を設定する。text を指定した場合は、ファイル名の代わりに表示する
    pub fn set_path_state(&mut self, state: FileState, is_dir: bool, text: Option<String>) {
        self.state = state;
        self.is_dir = is_dir;
        self.icon = None;
        self.text = text.unwrap_or_else(|| {
            let path = self.path.as_deref().unwrap_or(Path::new(""));
            let name = path.file_name().unwrap_or(path.as_os_str());
            glib::markup_escape_text(&name.to_string_lossy()).into()
        });
    }
}

/// 比較結果を保持する木
#[derive(Clone)]
pub struct Tree {
    pub store: gtk::TreeStore,
    panes: usize,
}

impl Tree {
    pub fn new(panes: usize) -> Self {
        let store = gtk::TreeStore::new(&[glib::BoxedAnyObject::static_type()]);
        Self { store, panes }
    }

    pub fn row(&self, iter: &gtk::TreeIter) -> Rc<Row> {
        row_of(self.store.upcast_ref(), iter)
    }

    pub fn update(&self, iter: &gtk::TreeIter, change: impl FnOnce(&mut Row)) {
        let mut row = (*self.row(iter)).clone();
        change(&mut row);
        self.set_row(iter, row);
    }

    fn set_row(&self, iter: &gtk::TreeIter, row: Row) {
        self.store
            .set_value(iter, 0, &glib::BoxedAnyObject::new(Rc::new(row)).to_value());
    }

    pub fn paths(&self, iter: &gtk::TreeIter) -> Vec<Option<PathBuf>> {
        self.row(iter)
            .items
            .iter()
            .map(|item| item.path.clone())
            .collect()
    }

    pub fn path(&self, iter: &gtk::TreeIter, pane: usize) -> Option<PathBuf> {
        self.row(iter).items.get(pane)?.path.clone()
    }

    pub fn state(&self, iter: &gtk::TreeIter, pane: usize) -> FileState {
        self.row(iter).items[pane].state
    }

    pub fn append(
        &self,
        parent: Option<&gtk::TreeIter>,
        paths: impl IntoIterator<Item = PathBuf>,
    ) -> gtk::TreeIter {
        let items = paths
            .into_iter()
            .map(|path| Item {
                path: Some(path),
                ..Item::default()
            })
            .collect();
        self.insert_row(
            parent,
            None,
            Row {
                items,
                ..Row::default()
            },
        )
    }

    pub fn insert(&self, parent: &gtk::TreeIter, position: u32, row: Row) -> gtk::TreeIter {
        self.insert_row(Some(parent), Some(position), row)
    }

    fn insert_row(
        &self,
        parent: Option<&gtk::TreeIter>,
        position: Option<u32>,
        row: Row,
    ) -> gtk::TreeIter {
        let value = glib::BoxedAnyObject::new(Rc::new(row));
        // 値のない行が表示されないように、追加と同時に設定する
        self.store
            .insert_with_values(parent, position, &[(0, &value)])
    }

    pub fn append_empty(&self, parent: &gtk::TreeIter, text: &str) {
        let text = glib::markup_escape_text(text).to_string();
        let item = Item {
            state: FileState::Empty,
            text,
            ..Item::default()
        };
        self.insert_row(
            Some(parent),
            None,
            Row {
                items: vec![item; self.panes],
                ..Row::default()
            },
        );
    }

    pub fn append_error(&self, parent: &gtk::TreeIter, pane: usize, message: &str) {
        let mut items = vec![
            Item {
                state: FileState::Error,
                ..Item::default()
            };
            self.panes
        ];
        items[pane].text = glib::markup_escape_text(message).into();
        self.insert_row(
            Some(parent),
            None,
            Row {
                items,
                ..Row::default()
            },
        );
    }

    pub fn clear_children(&self, iter: &gtk::TreeIter) {
        while let Some(child) = self.store.iter_children(Some(iter)) {
            self.store.remove(&child);
        }
    }

    pub fn next_sibling(&self, iter: &gtk::TreeIter) -> Option<gtk::TreeIter> {
        let mut next = *iter;
        self.store.iter_next(&mut next).then_some(next)
    }

    pub fn children(&self, iter: &gtk::TreeIter) -> impl Iterator<Item = gtk::TreeIter> + use<> {
        let tree = self.clone();
        let first = self.store.iter_children(Some(iter));
        std::iter::successors(first, move |iter| tree.next_sibling(iter))
    }

    /// 表示順で iter より後ろにある行。閉じたフォルダ内の行も含む
    pub fn after(&self, iter: &gtk::TreeIter) -> impl Iterator<Item = gtk::TreeIter> + use<> {
        let tree = self.clone();
        let next = move |iter: &gtk::TreeIter| {
            if let Some(child) = tree.store.iter_children(Some(iter)) {
                return Some(child);
            }
            let ancestors = std::iter::successors(Some(*iter), |iter| tree.store.iter_parent(iter));
            ancestors
                .into_iter()
                .find_map(|iter| tree.next_sibling(&iter))
        };
        std::iter::successors(next(iter), next.clone())
    }

    fn before(&self, iter: &gtk::TreeIter) -> impl Iterator<Item = gtk::TreeIter> + use<> {
        let tree = self.clone();
        let previous = move |iter: &gtk::TreeIter| {
            let mut sibling = *iter;
            if !tree.store.iter_previous(&mut sibling) {
                return tree.store.iter_parent(iter);
            }
            let last_child = |iter: &gtk::TreeIter| {
                let count = tree.store.iter_n_children(Some(iter));
                (count > 0).then(|| tree.store.iter_nth_child(Some(iter), count - 1))?
            };
            std::iter::successors(Some(sibling), last_child).last()
        };
        std::iter::successors(previous(iter), previous.clone())
    }

    /// 前後にある変更された行。状態は最初のペインで判定する
    pub fn neighbor_changes(
        &self,
        path: &gtk::TreePath,
    ) -> (Option<gtk::TreePath>, Option<gtk::TreePath>) {
        let Some(iter) = self.store.iter(path) else {
            return (None, None);
        };
        let find = |mut rows: Box<dyn Iterator<Item = gtk::TreeIter>>| {
            rows.find(|iter| self.state(iter, 0).is_change())
                .map(|iter| self.store.path(&iter))
        };
        (
            find(Box::new(self.before(&iter))),
            find(Box::new(self.after(&iter))),
        )
    }

    /// ルートより下にある、指定した状態の行。状態は最初のペインで判定する
    pub fn rows_in(&self, states: &[FileState]) -> Vec<gtk::TreeIter> {
        let Some(root) = self.store.iter_first() else {
            return Vec::new();
        };
        self.after(&root)
            .filter(|iter| states.contains(&self.state(iter, 0)))
            .collect()
    }

    /// 削除された行の代わりに選択する、次の行、前の行または親の行
    pub fn nearest(&self, path: &gtk::TreePath) -> Option<gtk::TreePath> {
        let mut path = path.clone();
        while path.depth() > 0 {
            if self.store.iter(&path).is_some() {
                return Some(path);
            }
            if !path.prev() {
                path.up();
            }
        }
        None
    }
}

fn row_of(model: &gtk::TreeModel, iter: &gtk::TreeIter) -> Rc<Row> {
    let value: Option<glib::BoxedAnyObject> = model.get(iter, 0);
    value
        .map(|value| value.borrow::<Rc<Row>>().clone())
        .unwrap_or_default()
}

/// 入力した文字列に一致する行を検索できるようにする
pub fn setup_view(view: &MeldTreeView, tree: &Tree) {
    view.set_model(Some(&tree.store));
    view.set_search_column(0);
    view.set_search_equal_func(|model, _, key, iter| {
        // 区切り文字を含む場合はパス全体を、すべて小文字の場合は大文字と小文字を区別せずに検索する
        let (whole_path, ignore_case) = (key.contains('/'), key.to_lowercase() == key);
        let row = row_of(model, iter);
        let found = row
            .items
            .iter()
            .filter_map(|item| item.path.as_ref())
            .any(|path| {
                let name = if whole_path {
                    Some(path.as_os_str())
                } else {
                    path.file_name()
                };
                let name = name.unwrap_or_default().to_string_lossy();
                if ignore_case {
                    name.to_lowercase().contains(key)
                } else {
                    name.contains(key)
                }
            });
        // GTK は、一致する場合に false を要求する
        !found
    });
}

pub fn name_column(title: &str, pane: usize) -> gtk::TreeViewColumn {
    let column = gtk::TreeViewColumn::builder()
        .title(title)
        .resizable(true)
        .build();
    let icon = EmblemRenderer::default();
    column.pack_start(&icon, false);
    column.set_cell_data_func(&icon, move |_, cell, model, iter| {
        let row = row_of(model, iter);
        let Some(item) = row.items.get(pane) else {
            return;
        };
        let cell = cell.downcast_ref::<EmblemRenderer>().unwrap();
        let name = item.icon.or_else(|| item.state.icon(item.is_dir));
        // エラーの行では、エラーのないペインに何も表示しない
        let name = name.filter(|_| !item.text.is_empty());
        cell.set_icon(name, item.state.icon_color().filter(|_| !item.is_dir));
    });
    let text = gtk::CellRendererText::new();
    column.pack_start(&text, true);
    column.set_cell_data_func(&text, move |_, cell, model, iter| {
        let row = row_of(model, iter);
        let Some(item) = row.items.get(pane) else {
            return;
        };
        let state = item.state;
        let slant = if state.is_italic() {
            pango::Style::Italic
        } else {
            pango::Style::Normal
        };
        // set_weight は CellRendererText と TextTag で型が異なるため、数値で指定する
        let weight = if state.is_bold() { 700 } else { 400 };
        cell.set_properties(&[
            ("markup", &item.text),
            ("foreground-rgba", &state.color()),
            ("style", &slant),
            ("weight", &weight),
            ("strikethrough", &state.is_struck()),
        ]);
    });
    column
}

pub fn text_column(title: &str, text: impl Fn(&Row) -> String + 'static) -> gtk::TreeViewColumn {
    let column = gtk::TreeViewColumn::builder()
        .title(title)
        .resizable(true)
        .build();
    let renderer = gtk::CellRendererText::new();
    column.pack_start(&renderer, true);
    column.set_cell_data_func(&renderer, move |_, cell, model, iter| {
        cell.set_property("markup", text(&row_of(model, iter)));
    });
    column
}

pub fn selected_rows(view: &impl IsA<gtk::TreeView>) -> Vec<gtk::TreePath> {
    view.selection().selected_rows().0
}
