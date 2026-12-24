// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010, 2012-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2012 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2012-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/_vc.py、meld/vc/__init__.py、meld/vc/_null.py を Rust へ移植したもの

mod bzr;
mod cvs;
mod darcs;
mod git;
mod mercurial;
mod svn;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gettextrs::gettext;
use gtk::{gio, glib, prelude::*};

use crate::tree::FileState;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// 競合のない部分をマージし、競合する部分を共通の祖先の内容としたもの
    Merged,
    Local,
    Remote,
}

#[derive(Clone, Copy, Debug)]
pub enum Action<'a> {
    Commit(&'a str),
    Update,
    Push,
    Add,
    Remove,
    Revert,
    Resolve,
    Unstage,
}

/// 画面から実行するコマンド
#[derive(Debug, PartialEq, Eq)]
pub struct Task {
    pub args: Vec<OsString>,
    pub dir: PathBuf,
}

impl Task {
    fn new(args: &[&str], files: &[PathBuf], dir: &Path) -> Self {
        let files = files.iter().map(|file| match file.strip_prefix(dir) {
            Ok(relative) if relative.as_os_str().is_empty() => ".".into(),
            // ハイフンで始まるファイル名が、オプションとみなされないようにする
            Ok(relative) if relative.as_os_str().as_bytes().starts_with(b"-") => {
                Path::new(".").join(relative).into_os_string()
            }
            Ok(relative) => relative.into(),
            Err(_) => file.clone().into_os_string(),
        });
        Self {
            args: args.iter().map(OsString::from).chain(files).collect(),
            dir: dir.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: PathBuf,
    pub state: FileState,
    pub is_dir: bool,
    pub details: String,
}

impl Entry {
    /// 削除されておらず、ファイルシステム上に存在する
    pub fn is_present(&self) -> bool {
        !matches!(self.state, FileState::Removed | FileState::Missing)
    }

    /// Pango マークアップ
    pub fn status(&self) -> String {
        match self.state {
            FileState::Ignored => gettext("Ignored"),
            FileState::Unversioned => gettext("Unversioned"),
            FileState::Normal | FileState::NoChange | FileState::Empty => String::new(),
            FileState::Error => gettext("Error"),
            FileState::New => gettext("Newly added"),
            FileState::Modified => gettext("Modified"),
            FileState::Renamed => gettext("Renamed"),
            FileState::Conflict => format!("<b>{}</b>", gettext("Conflict")),
            FileState::Removed => gettext("Removed"),
            FileState::Missing => gettext("Missing"),
            FileState::NonExist => gettext("Not present"),
            FileState::Scanning => gettext("Scanning…"),
        }
    }

    /// 設定 vc-status-filters の値で表示の対象となるかどうか。フォルダは内容を調べるために残す
    pub fn matches(&self, filter: &str) -> bool {
        match filter {
            "modified" => {
                self.state >= FileState::New || self.is_dir && self.state > FileState::Unversioned
            }
            "normal" => self.state == FileState::Normal,
            "unknown" => {
                self.state == FileState::Unversioned
                    || self.is_dir && self.state > FileState::Ignored
            }
            "ignored" => self.state == FileState::Ignored || self.is_dir,
            _ => false,
        }
    }
}

/// 変更のあるファイルの状態。ここにないファイルは、変更がないものとみなす
#[derive(Default)]
pub struct Cache {
    states: HashMap<PathBuf, FileState>,
    details: HashMap<PathBuf, String>,
    /// ファイルシステム上に存在しないファイルを、親フォルダごとに保持する
    missing: HashMap<PathBuf, BTreeSet<OsString>>,
    /// 変更後の名前に対応する、変更前の名前
    renames: HashMap<PathBuf, PathBuf>,
}

impl Cache {
    fn set(&mut self, path: PathBuf, state: FileState) {
        if matches!(state, FileState::Removed | FileState::Missing)
            && let (Some(folder), Some(name)) = (path.parent(), path.file_name())
        {
            self.missing
                .entry(folder.into())
                .or_default()
                .insert(name.into());
        }
        self.states.insert(path, state);
    }

    fn clear_under(&mut self, path: &Path) {
        self.states.retain(|known, _| !known.starts_with(path));
        self.details.retain(|known, _| !known.starts_with(path));
        self.renames.retain(|known, _| !known.starts_with(path));
        self.missing.retain(|folder, names| {
            names.retain(|name| !folder.join(name).starts_with(path));
            !names.is_empty()
        });
    }
}

trait Backend {
    fn name(&self) -> &'static str;
    fn command(&self) -> &'static str;
    /// 管理用のフォルダの名前
    fn folder(&self) -> &'static str;

    fn find_root(&self, location: &Path) -> Option<PathBuf> {
        let is_root = |path: &&Path| path.join(self.folder()).is_dir();
        location.ancestors().find(is_root).map(Path::to_path_buf)
    }

    fn is_installed(&self) -> bool {
        run_silently(&[self.command()], Path::new("/")).is_ok()
    }

    fn is_valid(&self, location: &Path) -> bool;

    /// path 以下の状態を取得する。範囲を限定できない場合は、すべての状態を取得してよい
    fn read_states(&self, vc: &Vc, path: &Path, cache: &mut Cache) -> io::Result<()>;

    /// 操作に対応していない場合は空を返す
    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task>;

    /// 作業コピーの基準となる版の内容を出力するコマンド
    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString>;

    fn conflict_file(
        &self,
        _vc: &Vc,
        _path: &Path,
        _side: Conflict,
    ) -> Option<io::Result<Version>> {
        None
    }

    /// 対応していない場合は None
    fn files_to_commit(&self, _vc: &Vc, _paths: &[PathBuf]) -> Option<Vec<String>> {
        None
    }

    fn commit_message(&self, _vc: &Vc) -> Option<String> {
        None
    }

    fn push_summary(&self, _vc: &Vc) -> String {
        String::new()
    }
}

/// 比較に使用するファイル
#[derive(Debug)]
pub struct Version {
    pub path: PathBuf,
    pub is_temporary: bool,
}

const BACKENDS: [&dyn Backend; 6] = [
    &git::Git,
    &mercurial::Mercurial,
    &bzr::Bazaar,
    &svn::Subversion,
    &darcs::Darcs,
    &cvs::Cvs,
];

/// バージョン管理が見つからない場合に使用する
struct Null;

impl Backend for Null {
    fn name(&self) -> &'static str {
        "None"
    }

    fn command(&self) -> &'static str {
        "cat"
    }

    fn folder(&self) -> &'static str {
        "."
    }

    fn is_valid(&self, _location: &Path) -> bool {
        true
    }

    fn read_states(&self, _vc: &Vc, _path: &Path, _cache: &mut Cache) -> io::Result<()> {
        Ok(())
    }

    fn tasks(&self, _vc: &Vc, _action: Action, _files: &[PathBuf]) -> Vec<Task> {
        Vec::new()
    }

    fn show_args(&self, _vc: &Vc, path: &Path) -> Vec<OsString> {
        vec!["cat".into(), "--".into(), path.into()]
    }
}

pub struct Vc {
    backend: &'static dyn Backend,
    pub root: PathBuf,
    /// 比較対象のフォルダ。リポジトリ内のフォルダでもよい
    pub location: PathBuf,
    cache: RefCell<Cache>,
}

/// 指定した場所で使用できるバージョン管理の候補
pub struct Candidate {
    pub label: String,
    pub vc: Option<Vc>,
}

/// リポジトリの検出結果を、優先順に返す
pub fn candidates(location: &Path) -> Vec<Candidate> {
    BACKENDS
        .into_iter()
        .map(|backend| {
            let problem = |message: String| Candidate {
                label: message
                    .replace("%(name)s", backend.name())
                    .replace("%(cmd)s", backend.command()),
                vc: None,
            };
            let Some(root) = backend.find_root(location) else {
                return problem(gettext("%(name)s (not found)"));
            };
            if !backend.is_installed() {
                return problem(gettext("%(name)s (%(cmd)s not installed)"));
            }
            if !backend.is_valid(location) {
                return problem(gettext("%(name)s (invalid repository)"));
            }
            Candidate {
                label: backend.name().into(),
                vc: Some(Vc::new(backend, root, location)),
            }
        })
        .collect()
}

pub fn null(location: &Path) -> Candidate {
    Candidate {
        label: gettext("None"),
        vc: Some(Vc::new(&Null, location.into(), location)),
    }
}

impl Vc {
    fn new(backend: &'static dyn Backend, root: PathBuf, location: &Path) -> Self {
        Self {
            backend,
            root,
            location: location.into(),
            cache: RefCell::default(),
        }
    }

    pub fn name(&self) -> String {
        gettext(self.backend.name())
    }

    /// path 以下の状態を読み込み直す。None の場合は location 以下を対象とする
    pub fn refresh(&self, path: Option<&Path>) -> io::Result<()> {
        let path = path.unwrap_or(&self.location);
        let mut cache = self.cache.borrow_mut();
        cache.clear_under(path);
        self.backend.read_states(self, path, &mut cache)
    }

    fn entry_of(&self, path: PathBuf, is_dir: bool) -> Entry {
        let cache = self.cache.borrow();
        Entry {
            state: cache.states.get(&path).copied().unwrap_or_default(),
            details: cache.details.get(&path).cloned().unwrap_or_default(),
            path,
            is_dir,
        }
    }

    pub fn entry(&self, path: &Path) -> Entry {
        let is_dir = path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir());
        self.entry_of(path.into(), is_dir)
    }

    pub fn entries(&self, folder: &Path) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_name() != self.backend.folder() {
                entries.push(self.entry_of(entry.path(), entry.file_type()?.is_dir()));
            }
        }
        let missing: Vec<PathBuf> = self
            .cache
            .borrow()
            .missing
            .get(folder)
            .into_iter()
            .flatten()
            .map(|name| folder.join(name))
            .collect();
        for path in missing {
            // インデックスからのみ削除されたファイルは、ファイルシステム上に残っている
            if !entries.iter().any(|entry| entry.path == path) {
                entries.push(self.entry_of(path, false));
            }
        }
        Ok(entries)
    }

    pub fn tasks(&self, action: Action, files: &[PathBuf]) -> Vec<Task> {
        self.backend.tasks(self, action, files)
    }

    pub fn supports(&self, action: Action) -> bool {
        !self
            .tasks(action, std::slice::from_ref(&self.location))
            .is_empty()
    }

    /// 選択したファイルのすべてに対して実行できるかどうか
    pub fn is_valid_action(&self, action: Action, selected: &[(PathBuf, FileState)]) -> bool {
        use FileState::{Conflict, Ignored, Modified, New, Normal, Removed, Unversioned};
        let all = |valid: fn(FileState) -> bool| selected.iter().all(|(_, state)| valid(*state));
        let is_valid = match action {
            Action::Update | Action::Push => true,
            // フォルダの状態には内容の変更が反映されないため、変更がない場合も対象とする
            Action::Commit(_) => all(|state| !matches!(state, Unversioned | Ignored)),
            _ if selected.is_empty() => false,
            Action::Add => all(|state| !matches!(state, Normal | Removed)),
            Action::Resolve => all(|state| state == Conflict),
            Action::Remove => {
                all(|state| !matches!(state, Unversioned | Ignored | Removed))
                    && selected.iter().all(|(path, _)| *path != self.root)
            }
            Action::Revert => all(|state| !matches!(state, Unversioned | Normal | Ignored)),
            Action::Unstage => all(|state| matches!(state, Modified | New)),
        };
        is_valid && self.supports(action)
    }

    /// 基準となる版の内容を、一時ファイルに出力する
    pub fn repository_file(&self, path: &Path) -> io::Result<PathBuf> {
        let args = self.backend.show_args(self, path);
        // 新しいファイルのように取得できない場合は、空の内容とする
        let output = output_quietly(&args, &self.root)?;
        write_temporary("", path, &output)
    }

    /// 対応していない場合は None
    pub fn conflict_file(&self, path: &Path, side: Conflict) -> Option<io::Result<Version>> {
        self.backend.conflict_file(self, path, side)
    }

    pub fn files_to_commit(&self, paths: &[PathBuf]) -> Option<Vec<String>> {
        self.backend.files_to_commit(self, paths)
    }

    pub fn commit_message(&self) -> Option<String> {
        self.backend.commit_message(self)
    }

    pub fn push_summary(&self) -> String {
        self.backend.push_summary(self)
    }

    fn run(&self, args: &[&str], paths: &[&Path]) -> io::Result<Vec<u8>> {
        let args = args
            .iter()
            .map(OsStr::new)
            .chain(paths.iter().map(|path| path.as_os_str()));
        output(&args.collect::<Vec<_>>(), &self.location)
    }

    fn relative_to_root<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.root).unwrap_or(path)
    }
}

fn command(args: &[impl AsRef<OsStr>], dir: &Path) -> Command {
    let mut command = Command::new(&args[0]);
    command
        .args(&args[1..])
        .current_dir(dir)
        .stdin(Stdio::null());
    command
}

fn output(args: &[impl AsRef<OsStr>], dir: &Path) -> io::Result<Vec<u8>> {
    Ok(command(args, dir).stderr(Stdio::inherit()).output()?.stdout)
}

fn output_quietly(args: &[impl AsRef<OsStr>], dir: &Path) -> io::Result<Vec<u8>> {
    Ok(command(args, dir).output()?.stdout)
}

fn run_silently(args: &[&str], dir: &Path) -> io::Result<bool> {
    let mut command = command(args, dir);
    Ok(command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success())
}

fn lines(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
}

fn to_path(bytes: &[u8]) -> PathBuf {
    OsString::from_vec(bytes.to_vec()).into()
}

thread_local! {
    static TEMPORARY_FILES: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// 編集を防ぐため読み取り専用とし、リポジトリの内容を他のユーザーに公開しない
fn write_temporary(label: &str, original: &Path, contents: &[u8]) -> io::Result<PathBuf> {
    let extension = original.extension().unwrap_or_default().to_string_lossy();
    let separator = if extension.is_empty() { "" } else { "." };
    let template = format!("meld-tmp{label}-XXXXXX{separator}{extension}");
    let (file, _) = gio::File::new_tmp(Some(template)).map_err(io::Error::other)?;
    let path = file.path().ok_or(io::ErrorKind::NotFound)?;
    TEMPORARY_FILES.with_borrow_mut(|files| files.push(path.clone()));
    fs::File::create(&path)?.write_all(contents)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o400))?;
    Ok(path)
}

pub fn remove_temporary_files() {
    for path in TEMPORARY_FILES.take() {
        if let Err(e) = fs::remove_file(&path)
            && e.kind() != io::ErrorKind::NotFound
        {
            glib::g_warning!("meld", "{}: {e}", path.display());
        }
    }
}
