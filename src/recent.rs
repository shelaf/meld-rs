// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2012-2013, 2017-2018 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2019, 2024 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2023 Philipp Unger <philipp.unger.1988@gmail.com>
// Meld の meld/recent.py と meld/ui/recentselector.py を Rust へ移植したもの

use std::cell::RefCell;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::rc::Rc;

use gettextrs::gettext;
use gtk::{gio, glib, prelude::*};

use crate::archive;
use crate::config::{RESOURCE_BASE, USER_FOLDER};
use crate::doc::Doc;
use crate::files;
use crate::misc::shorten_names;

const MIME_TYPE: &str = "application/x-meld-comparison";
const GROUP: &str = "Comparison";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecentType {
    File,
    Folder,
    VersionControl,
    Merge,
}

impl RecentType {
    /// 比較ファイルに保存する名前。元の Meld と共通の形式とする
    fn name(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Folder => "Folder",
            Self::VersionControl => "Version control",
            Self::Merge => "Merge",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [Self::File, Self::Folder, Self::VersionControl, Self::Merge]
            .into_iter()
            .find(|kind| kind.name() == name)
    }
}

type Comparison = (RecentType, Vec<gio::File>);

/// 保存された比較を読み込む
pub fn read(file: &gio::File) -> Option<Comparison> {
    let key_file = glib::KeyFile::new();
    key_file
        .load_from_file(file.path()?, glib::KeyFileFlags::NONE)
        .ok()?;
    let kind = RecentType::from_name(&key_file.value(GROUP, "type").ok()?)?;
    let uris = key_file.value(GROUP, "uris").ok()?;
    Some((
        kind,
        uris.split(';')
            .filter(|uri| !uri.is_empty())
            .map(gio::File::for_uri)
            .collect(),
    ))
}

fn uris(files: &[gio::File]) -> Vec<String> {
    files.iter().map(|file| file.uri().into()).collect()
}

fn folder() -> PathBuf {
    glib::user_data_dir().join(USER_FOLDER)
}

/// 元の Meld は、デスクトップ共通の履歴にあるすべての比較を一覧に表示するため、専用の履歴を使用する。
/// 変更は破棄した時点で保存される
fn manager() -> gtk::RecentManager {
    glib::Object::builder()
        .property("filename", folder().join("recent.xbel"))
        .build()
}

fn write(kind: RecentType, files: &[gio::File]) -> io::Result<PathBuf> {
    let folder = folder();
    fs::create_dir_all(&folder)?;
    let letters = b"abcdefghijklmnopqrstuvwxyz0123456789_";
    let name: String = (0..8)
        .map(|_| letters[glib::random_int_range(0, letters.len() as i32) as usize] as char)
        .collect();
    let path = folder.join(format!("recent-{name}.meldcmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // KeyFile で保存すると、「=」の前後の空白と末尾の空行が元の Meld と異なる
    let uris = uris(files).join(";");
    write!(file, "[{GROUP}]\ntype = {}\nuris = {uris}\n\n", kind.name())?;
    Ok(path)
}

/// 項目の日時は manager が所有するため、項目を使用する間は manager を破棄してはならない
fn items(manager: &gtk::RecentManager) -> Vec<(gtk::RecentInfo, Comparison)> {
    let recent = manager.items().into_iter();
    recent
        .filter(|info| info.mime_type() == MIME_TYPE && info.exists())
        .filter_map(|info| {
            read(&gio::File::for_uri(&info.uri())).map(|comparison| (info, comparison))
        })
        .collect()
}

pub fn add(kind: RecentType, files: &[gio::File]) {
    // 展開したアーカイブは、終了時に削除される
    let is_temporary =
        |file| files::is_on_tmpfs(file) || archive::location_in_archive(file).is_some();
    if files.is_empty() || files.iter().any(is_temporary) {
        return;
    }
    let manager = manager();
    let existing = items(&manager)
        .into_iter()
        .find(|(_, (k, f))| *k == kind && uris(f) == uris(files));
    let uri = match existing {
        Some((info, _)) => info.uri().to_string(),
        None => match write(kind, files) {
            Ok(path) => gio::File::for_path(path).uri().to_string(),
            Err(e) => {
                glib::g_warning!("meld", "{e}");
                return;
            }
        },
    };
    let names: Vec<String> = files.iter().map(|file| file.parse_name().into()).collect();
    let display_name = match names.as_slice() {
        [_] => {
            let path = files::home_relative(&files[0]);
            format!("{} {path}", gettext("Version control:"))
        }
        _ => shorten_names(&names).join(" : "),
    };
    let executable = std::env::current_exe().unwrap_or_default();
    let data = gtk::RecentData::new(
        Some(&display_name),
        Some(&format!(
            "{} comparison\n{}",
            kind.name(),
            uris(files).join(", ")
        )),
        MIME_TYPE,
        "Meld",
        &format!("{} --comparison-file %u", executable.display()),
        &[],
        true,
    );
    manager.add_full(&uri, &data);
}

pub fn add_doc(doc: &dyn Doc) {
    if let Some((kind, files)) = doc.comparison() {
        add(kind, &files);
    }
}

/// 最近の比較を選択する一覧を、ポップオーバーの内容として設定する
pub fn setup_selector(popover: &gtk::Popover, on_open: impl Fn(String) + 'static) {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/recent-selector.ui"));
    let root: gtk::Grid = builder.object("root").unwrap();
    let list: gtk::ListBox = builder.object("recent_chooser").unwrap();
    let entry: gtk::SearchEntry = builder.object("search_entry").unwrap();
    let open: gtk::Button = builder.object("open_button").unwrap();
    let entries: Rc<RefCell<Vec<(String, String)>>> = Rc::default();

    list.set_filter_func(glib::clone!(
        #[strong]
        entries,
        #[weak]
        entry,
        #[upgrade_or]
        true,
        move |row| {
            let entries = entries.borrow();
            let name = entries
                .get(row.index() as usize)
                .map(|(name, _)| name.to_lowercase());
            name.is_none_or(|name| name.contains(&entry.text().to_lowercase()))
        }
    ));
    entry.connect_search_changed(glib::clone!(
        #[weak]
        list,
        move |_| list.invalidate_filter()
    ));
    list.connect_row_selected(glib::clone!(
        #[weak]
        open,
        move |_, row| open.set_sensitive(row.is_some())
    ));
    popover.connect_map(glib::clone!(
        #[strong]
        entries,
        #[weak]
        list,
        move |_| {
            let manager = manager();
            let mut found = items(&manager);
            found.sort_by_key(|(info, _)| std::cmp::Reverse(info.modified().to_unix()));
            list.remove_all();
            let names = found
                .iter()
                .map(|(info, _)| (info.display_name().into(), info.uri().into()));
            entries.replace(names.collect());
            for (name, _) in &*entries.borrow() {
                list.append(&gtk::Label::builder().label(name).xalign(0.0).build());
            }
        }
    ));
    list.connect_row_activated(glib::clone!(
        #[weak]
        popover,
        move |_, row| {
            popover.popdown();
            let uri = entries
                .borrow()
                .get(row.index() as usize)
                .map(|(_, uri)| uri.clone());
            if let Some(uri) = uri {
                on_open(uri);
            }
        }
    ));
    open.set_sensitive(false);
    open.connect_clicked(glib::clone!(
        #[weak]
        list,
        move |_| {
            if let Some(row) = list.selected_row() {
                row.emit_activate();
            }
        }
    ));
    popover.set_child(Some(&root));
}
