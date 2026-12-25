// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/dirdiff.py と meld/misc.py のファイル処理を Rust へ移植したもの

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;

use fancy_regex::Regex;
use futures_channel::oneshot;
use gtk::{gio, glib, prelude::*};

use crate::files::error_text;
use crate::filters::FilterEntry;
use crate::misc::{all_same, filter_ranges, remove_ranges};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Comparison {
    Same,
    /// フィルタを適用した場合にのみ同一
    SameFiltered,
    Different,
    Error,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// サイズと更新日時だけを比較する
    pub shallow: bool,
    /// 更新日時の精度。負の場合は更新日時を無視する
    pub time_resolution_ns: i64,
    pub apply_text_filters: bool,
    pub ignore_blank_lines: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stat {
    size: u64,
    mtime_ns: i128,
}

impl Stat {
    fn new(metadata: &fs::Metadata) -> Self {
        let mtime_ns =
            i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
        Self {
            size: metadata.len(),
            mtime_ns,
        }
    }

    fn shallow_equal(self, other: Self, resolution_ns: i64) -> bool {
        let resolution = i128::from(resolution_ns);
        self.size == other.size
            && (resolution <= 0
                || self.mtime_ns.div_euclid(resolution) == other.mtime_ns.div_euclid(resolution))
    }
}

#[derive(PartialEq, Eq, Hash)]
struct CacheKey {
    paths: Vec<PathBuf>,
    patterns: Vec<String>,
    need_contents: bool,
    ignore_blank_lines: bool,
}

static CACHE: LazyLock<Mutex<HashMap<CacheKey, (Vec<Stat>, Comparison)>>> =
    LazyLock::new(Mutex::default);

pub fn compare(paths: &[PathBuf], filters: &[Regex], options: Options) -> Comparison {
    if all_same(paths) {
        return Comparison::Same;
    }
    let Ok(metadata) = paths
        .iter()
        .map(fs::metadata)
        .collect::<io::Result<Vec<_>>>()
    else {
        return Comparison::Error;
    };
    if metadata.iter().all(fs::Metadata::is_dir) {
        return Comparison::Same;
    }
    if !metadata.iter().all(fs::Metadata::is_file) {
        return Comparison::Different;
    }

    let stats: Vec<Stat> = metadata.iter().map(Stat::new).collect();
    if options.shallow {
        let same = stats
            .iter()
            .all(|s| s.shallow_equal(stats[0], options.time_resolution_ns));
        return if same {
            Comparison::Same
        } else {
            Comparison::Different
        };
    }
    let same_size = stats.iter().all(|stat| stat.size == stats[0].size);
    let need_contents = options.ignore_blank_lines || options.apply_text_filters;
    if !need_contents && !same_size {
        return Comparison::Different;
    }

    let filters = if options.apply_text_filters {
        filters
    } else {
        &[]
    };
    let key = CacheKey {
        paths: paths.to_vec(),
        patterns: filters
            .iter()
            .map(|regex| regex.as_str().to_string())
            .collect(),
        need_contents,
        ignore_blank_lines: options.ignore_blank_lines,
    };
    let cached = CACHE
        .lock()
        .unwrap()
        .get(&key)
        .filter(|(cached, _)| *cached == stats)
        .map(|(_, result)| *result);
    if let Some(result) = cached {
        return result;
    }
    let result = compare_contents(paths, same_size, need_contents, filters, options);
    // 読み取りの失敗は一時的な場合があるため、保存しない
    let Ok(result) = result else {
        return Comparison::Error;
    };
    CACHE.lock().unwrap().insert(key, (stats, result));
    result
}

fn compare_contents(
    paths: &[PathBuf],
    same_size: bool,
    need_contents: bool,
    filters: &[Regex],
    options: Options,
) -> io::Result<Comparison> {
    if same_size && bytes_equal(paths)? {
        return Ok(Comparison::Same);
    }
    if !need_contents {
        return Ok(Comparison::Different);
    }
    for path in paths {
        let mut head = Vec::new();
        File::open(path)?.take(4096).read_to_end(&mut head)?;
        if head.contains(&0) {
            return Ok(Comparison::Different);
        }
    }
    let contents = paths.iter().map(fs::read).collect::<io::Result<Vec<_>>>()?;
    let normalized: Vec<String> = contents
        .iter()
        .map(|c| normalize(c, filters, options.ignore_blank_lines))
        .collect();
    Ok(if all_same(&normalized) {
        Comparison::SameFiltered
    } else {
        Comparison::Different
    })
}

fn bytes_equal(paths: &[PathBuf]) -> io::Result<bool> {
    let mut files = paths
        .iter()
        .map(File::open)
        .collect::<io::Result<Vec<_>>>()?;
    let mut chunks = vec![Vec::new(); files.len()];
    loop {
        for (file, chunk) in files.iter_mut().zip(&mut chunks) {
            chunk.clear();
            file.by_ref().take(1 << 16).read_to_end(chunk)?;
        }
        if !all_same(&chunks) {
            return Ok(false);
        }
        if chunks[0].is_empty() {
            return Ok(true);
        }
    }
}

/// 改行コードの差異を除き、テキストフィルタを適用する
fn normalize(contents: &[u8], filters: &[Regex], ignore_blank_lines: bool) -> String {
    // UTF-8 でない場合も正規表現を適用できるように、各バイトを1文字とみなす
    let text = std::str::from_utf8(contents).map_or_else(
        |_| contents.iter().map(|&b| char::from(b)).collect(),
        Cow::Borrowed,
    );
    let join = |text: &str| {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let lines = text.strip_suffix('\n').unwrap_or(&text).split('\n');
        lines
            .filter(|line| !ignore_blank_lines || !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = join(&text);
    if filters.is_empty() {
        return text;
    }
    let filtered = remove_ranges(&text, &filter_ranges(&text, filters));
    // ファイル比較と同様に、改行を除去するフィルタは適用しない
    filtered.map_or(text, |filtered| {
        if ignore_blank_lines {
            join(&filtered)
        } else {
            filtered
        }
    })
}

/// 各ペインにある名前を対応付けた一覧
pub struct Listing {
    panes: usize,
    ignore_case: bool,
    normalize_encoding: bool,
    items: BTreeMap<String, Vec<Option<String>>>,
    stripped: HashMap<String, String>,
    /// 同じ名前とみなされたために表示されないファイルと、代わりに表示されるファイル
    pub shadowed: Vec<(usize, String, String)>,
    /// 前後の空白だけが他と異なるファイル
    pub whitespace: Vec<(usize, String)>,
}

impl Listing {
    pub fn new(panes: usize, ignore_case: bool, normalize_encoding: bool) -> Self {
        Self {
            panes,
            ignore_case,
            normalize_encoding,
            items: BTreeMap::new(),
            stripped: HashMap::new(),
            shadowed: Vec::new(),
            whitespace: Vec::new(),
        }
    }

    pub fn add(&mut self, pane: usize, name: String) {
        let mut key = name.clone();
        if self.ignore_case {
            key = key.to_lowercase();
        }
        if self.normalize_encoding {
            key = glib::normalize(&key, glib::NormalizeMode::DefaultCompose).into();
        }
        let stripped = key.trim().to_string();
        let known = self.stripped.entry(stripped).or_insert_with(|| key.clone());
        if *known != key {
            self.whitespace.push((pane, name.clone()));
        }
        let row = self
            .items
            .entry(key)
            .or_insert_with(|| vec![None; self.panes]);
        match &row[pane] {
            Some(existing) => self.shadowed.push((pane, name, existing.clone())),
            None => row[pane] = Some(name),
        }
    }

    /// 存在しないペインの名前は、他のペインの名前で補う
    pub fn rows(&self) -> Vec<Vec<String>> {
        let mut rows: Vec<Vec<String>> = self
            .items
            .values()
            .map(|names| {
                let known = names.iter().flatten().next().cloned().unwrap_or_default();
                names
                    .iter()
                    .map(|name| name.clone().unwrap_or_else(|| known.clone()))
                    .collect()
            })
            .collect();
        rows.sort();
        rows
    }
}

#[derive(Clone, Default)]
pub struct ScanOptions {
    pub compare: Options,
    pub text_filters: Vec<Regex>,
    pub name_filters: Vec<FilterEntry>,
    pub ignore_symlinks: bool,
    pub ignore_case: bool,
    pub normalize_encoding: bool,
    pub show_same: bool,
    pub show_new: bool,
    pub show_modified: bool,
}

pub struct FileInfo {
    pub is_dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mode: u32,
    pub link: Option<PathBuf>,
}

/// 各ペインの対応するファイルを比較した結果
pub struct Entry {
    pub paths: Vec<PathBuf>,
    /// 存在しない場合は None
    pub files: Vec<Option<FileInfo>>,
    /// 存在するファイルだけを比較した結果
    pub comparison: Comparison,
}

impl Entry {
    pub fn new(paths: Vec<PathBuf>, options: &ScanOptions) -> Self {
        let files: Vec<_> = paths
            .iter()
            .map(|path| {
                let metadata = path.metadata().ok()?;
                Some(FileInfo {
                    is_dir: metadata.is_dir(),
                    size: metadata.len(),
                    mtime: metadata.mtime(),
                    mode: metadata.mode(),
                    link: fs::read_link(path).ok(),
                })
            })
            .collect();
        let present: Vec<PathBuf> = paths
            .iter()
            .zip(&files)
            .filter(|(_, file)| file.is_some())
            .map(|(path, _)| path.clone())
            .collect();
        let comparison = compare(&present, &options.text_filters, options.compare);
        Self {
            paths,
            files,
            comparison,
        }
    }

    fn is_shown(&self, options: &ScanOptions) -> bool {
        let present = self.files.iter().flatten().count();
        // すべてのペインにあるフォルダは、内容が空の場合にのみ走査の後で取り除く
        if self
            .files
            .iter()
            .all(|file| file.as_ref().is_some_and(|file| file.is_dir))
        {
            return true;
        }
        if present == 1 {
            return options.show_new;
        }
        let is_same = matches!(self.comparison, Comparison::Same | Comparison::SameFiltered);
        if present == self.files.len() {
            return if is_same {
                options.show_same
            } else {
                options.show_modified
            };
        }
        // 3つのうち2つだけにあり、内容も異なる場合は、追加と変更の両方とみなす
        options.show_new || (options.show_modified && !is_same)
    }
}

pub type LinkId = (u64, u64);

/// 各ペインのフォルダの内容を、名前で対応付けたもの
#[derive(Default)]
pub struct Folder {
    /// フォルダが存在するペインの数
    pub present: usize,
    pub different: bool,
    /// 読み取りのエラーが発生したペインとその内容
    pub errors: Vec<(usize, String)>,
    /// 名前を文字列に変換できないファイル
    pub invalid: Vec<(usize, String)>,
    pub shadowed: Vec<(usize, String, String)>,
    pub whitespace: Vec<(usize, String)>,
    /// 含まれるシンボリックリンク
    pub links: Vec<LinkId>,
    /// 各フォルダと、先読みしたその内容
    pub dirs: Vec<(Entry, Option<oneshot::Receiver<Folder>>)>,
    pub files: Vec<oneshot::Receiver<Vec<Entry>>>,
}

/// 結果を受け取る側が破棄された場合、開始前の処理は実行しない
fn run<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> oneshot::Receiver<T> {
    // gio::spawn_blocking では、大量の処理の待機中に、他の画面の処理を開始できない
    static POOL: LazyLock<glib::ThreadPool> = LazyLock::new(|| {
        let threads = thread::available_parallelism().map_or(1, |n| n.get() as u32);
        glib::ThreadPool::shared(Some(threads)).unwrap()
    });
    let (sender, receiver) = oneshot::channel();
    let job = move || {
        if !sender.is_canceled() {
            let _ = sender.send(job());
        }
    };
    POOL.push(job).unwrap();
    receiver
}

/// フォルダの内容を別スレッドで比較する。known に含まれるリンクは除外する
pub fn scan_folder(
    roots: Vec<PathBuf>,
    known: HashSet<LinkId>,
    options: Arc<ScanOptions>,
) -> oneshot::Receiver<Folder> {
    run(move || list_folder(&roots, known, &options))
}

fn list_folder(
    roots: &[PathBuf],
    mut known: HashSet<LinkId>,
    options: &Arc<ScanOptions>,
) -> Folder {
    let mut folder = Folder::default();
    let listing = || Listing::new(roots.len(), options.ignore_case, options.normalize_encoding);
    let (mut dirs, mut files) = (listing(), listing());
    for (pane, root) in roots.iter().enumerate().filter(|(_, root)| root.is_dir()) {
        folder.present += 1;
        let entries =
            fs::read_dir(root).and_then(|entries| entries.collect::<io::Result<Vec<_>>>());
        let entries = match entries {
            Ok(entries) => entries,
            Err(e) => {
                folder.errors.push((pane, error_text(&e)));
                folder.different = true;
                continue;
            }
        };
        for entry in entries {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if options
                .name_filters
                .iter()
                .any(|filter| filter.active && filter.is_match(&text))
            {
                continue;
            }
            let name = match name.into_string() {
                Ok(name) => name,
                Err(name) => {
                    let path = root.join(escape_invalid(&name));
                    let path = path.to_string_lossy().into_owned();
                    folder.invalid.push((pane, path));
                    continue;
                }
            };
            let path = entry.path();
            let metadata = match path.symlink_metadata() {
                Ok(metadata) if !metadata.is_symlink() => metadata,
                Ok(_) if options.ignore_symlinks => continue,
                Ok(link) => {
                    // 循環するリンクをたどり続けないようにする
                    let id = (link.dev(), link.ino());
                    if !known.insert(id) {
                        continue;
                    }
                    folder.links.push(id);
                    match path.metadata() {
                        Ok(metadata) => metadata,
                        Err(e) => {
                            let message = match e.kind() {
                                io::ErrorKind::NotFound => format!("{name}: Dangling symlink"),
                                _ => format!("{name}: {}", error_text(&e)),
                            };
                            folder.errors.push((pane, message));
                            folder.different = true;
                            continue;
                        }
                    }
                }
                Err(e) => {
                    let message = format!("{name}: {}", error_text(&e));
                    folder.errors.push((pane, message));
                    continue;
                }
            };
            if metadata.is_dir() {
                dirs.add(pane, name);
            } else if metadata.is_file() {
                files.add(pane, name);
            }
        }
    }

    let rows = |listing: &Listing| -> Vec<Vec<PathBuf>> {
        let rows = listing.rows().into_iter();
        rows.map(|names| roots.iter().zip(names).map(|(r, n)| r.join(n)).collect())
            .collect()
    };
    for paths in rows(&dirs) {
        let entry = Entry::new(paths.clone(), options);
        if !entry.is_shown(options) {
            continue;
        }
        // リンクをたどるかどうかは、表示順で前にあるフォルダの内容にも依存する
        let has_link = entry.files.iter().flatten().any(|f| f.link.is_some());
        let content = (!has_link).then(|| scan_folder(paths, HashSet::new(), options.clone()));
        folder.dirs.push((entry, content));
    }
    let mut paths = rows(&files).into_iter();
    loop {
        // 1件ずつでは、小さいファイルの場合に受け渡しの負荷が比較を上回る
        let chunk: Vec<_> = paths.by_ref().take(8).collect();
        if chunk.is_empty() {
            break;
        }
        let options = options.clone();
        folder.files.push(run(move || {
            let entries = chunk.into_iter().map(|paths| Entry::new(paths, &options));
            entries.filter(|entry| entry.is_shown(&options)).collect()
        }));
    }
    for listing in [dirs, files] {
        folder.shadowed.extend(listing.shadowed);
        folder.whitespace.extend(listing.whitespace);
    }
    folder
}

/// 文字列に変換できないバイトを、元の Meld と同じ表記で示す
fn escape_invalid(name: &OsStr) -> String {
    let mut text = String::new();
    for chunk in name.as_bytes().utf8_chunks() {
        text += chunk.valid();
        for byte in chunk.invalid() {
            // Python は不正なバイトを U+DC00 以降の文字として扱い、その UTF-8 表現を表示する
            text += &format!(
                r"\xed\x{:02x}\x{:02x}",
                0xb0 | byte >> 6,
                0x80 | byte & 0x3f
            );
        }
    }
    text
}

/// 権限や属性の変更に対応しないファイルシステムでは、その失敗を無視する
fn copy_attributes(source: &Path, target: &Path) -> Result<(), String> {
    let result = gio::File::for_path(source).copy_attributes(
        &gio::File::for_path(target),
        gio::FileCopyFlags::NONE,
        gio::Cancellable::NONE,
    );
    match result {
        Err(e)
            if !e.matches(gio::IOErrorEnum::PermissionDenied)
                && !e.matches(gio::IOErrorEnum::NotSupported) =>
        {
            Err(format!("{}: '{}'", e.message(), target.display()))
        }
        _ => Ok(()),
    }
}

/// 失敗した場所を含むエラー文にする
pub fn at(path: &Path) -> impl Fn(io::Error) -> String {
    move |e| format!("{}: '{}'", error_text(&e), path.display())
}

fn copy_link(source: &Path, target: &Path) -> Result<(), String> {
    if target
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_dir())
    {
        fs::remove_file(target).map_err(at(target))?;
    }
    symlink(fs::read_link(source).map_err(at(source))?, target).map_err(at(target))
}

/// シンボリックリンクは、リンクのまま複製する
pub fn copy_file(source: &Path, target: &Path) -> Result<(), String> {
    if source.is_symlink() {
        return copy_link(source, target);
    }
    let file_type = source.metadata().map_err(at(source))?.file_type();
    if file_type.is_fifo() || file_type.is_socket() || !file_type.is_file() {
        return Err("Not a file".into());
    }
    // fs::copy は、権限を変更できないファイルシステムで失敗する
    let mut input = File::open(source).map_err(at(source))?;
    let mut output = File::create(target).map_err(at(target))?;
    io::copy(&mut input, &mut output).map_err(at(target))?;
    copy_attributes(source, target)
}

/// 複製先に既にあるファイルのうち、複製元にないものは残す
pub fn copy_tree(source: &Path, target: &Path) -> Result<(), String> {
    if source.is_symlink() {
        return copy_link(source, target);
    }
    if !source.is_dir() {
        return copy_file(source, target);
    }
    if !target.is_dir() {
        fs::create_dir(target).map_err(at(target))?;
    }
    for entry in fs::read_dir(source).map_err(at(source))? {
        let entry = entry.map_err(at(source))?;
        copy_tree(&entry.path(), &target.join(entry.file_name()))?;
    }
    copy_attributes(source, target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{FilterType, compile};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("meld-{name}-{}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn file_comparison() {
        let dir = TempDir::new("compare");
        let text = |blank_lines, filter: Option<&str>| {
            let options = Options {
                apply_text_filters: true,
                ignore_blank_lines: blank_lines,
                ..Options::default()
            };
            let filters: Vec<_> = filter
                .map(|f| compile(f, FilterType::Regex).unwrap())
                .into_iter()
                .collect();
            move |a: &Path, b: &Path| compare(&[a.into(), b.into()], &filters, options)
        };
        let base = dir.file("base", b"one\ntwo\n");
        let same = dir.file("same", b"one\ntwo\n");
        let crlf = dir.file("crlf", b"one\r\ntwo\r\n");
        let blank = dir.file("blank", b"one\n\n\ntwo");
        let comment = dir.file("comment", b"one # note\ntwo\n");
        let binary = dir.file("binary", b"one\n\0two\n");
        let plain = |a: &Path, b: &Path| compare(&[a.into(), b.into()], &[], Options::default());

        assert_eq!(plain(&base, &same), Comparison::Same);
        assert_eq!(plain(&base, &crlf), Comparison::Different);
        assert_eq!(plain(&base, &dir.0), Comparison::Different);
        assert_eq!(plain(&base, &dir.0.join("missing")), Comparison::Error);
        // テキストとして比較する場合は、改行コードの差異を無視する
        assert_eq!(text(false, None)(&base, &crlf), Comparison::SameFiltered);
        assert_eq!(text(false, None)(&base, &blank), Comparison::Different);
        assert_eq!(text(true, None)(&base, &blank), Comparison::SameFiltered);
        assert_eq!(
            text(false, Some(" #.*"))(&base, &comment),
            Comparison::SameFiltered
        );
        assert_eq!(text(true, None)(&base, &binary), Comparison::Different);
        // 内容が変化した場合は、以前の結果を使用しない
        dir.file("same", b"one\ntwo changed\n");
        assert_eq!(plain(&base, &same), Comparison::Different);
    }

    #[test]
    fn scanning() {
        let dir = TempDir::new("scan");
        let roots: Vec<PathBuf> = ["a", "b"].map(|name| dir.0.join(name)).into();
        for root in &roots {
            fs::create_dir_all(root.join("sub/deep")).unwrap();
            for i in 0..20 {
                fs::write(root.join(format!("{i:02}")), b"same").unwrap();
            }
        }
        dir.file("a/05", b"changed");
        dir.file("b/new", b"");
        dir.file("a/sub/skip.o", b"");
        symlink("..", roots[0].join("sub/link")).unwrap();
        symlink("missing", roots[1].join("sub/broken")).unwrap();
        let context = glib::MainContext::new();
        let scan = |folder: &str, known: HashSet<LinkId>, options: &ScanOptions| {
            let roots = roots.iter().map(|root| root.join(folder)).collect();
            context
                .block_on(scan_folder(roots, known, Arc::new(options.clone())))
                .unwrap()
        };
        let names = |folder: Folder| -> Vec<(String, Comparison)> {
            let files = folder.files.into_iter();
            let files = files.flat_map(|entries| context.block_on(entries).unwrap());
            files
                .map(|entry| {
                    let name = entry.paths[0].file_name().unwrap();
                    (name.to_string_lossy().into_owned(), entry.comparison)
                })
                .collect()
        };
        let mut options = ScanOptions {
            name_filters: vec![FilterEntry::new("", true, "*.o", FilterType::Shell)],
            show_same: true,
            show_new: true,
            show_modified: true,
            ..ScanOptions::default()
        };

        // 並列に比較しても、名前の順に並ぶ
        let files = names(scan("", HashSet::new(), &options));
        assert_eq!(files.len(), 21);
        assert!(files.is_sorted_by_key(|(name, _)| name.clone()));
        assert_eq!(files[5], ("05".into(), Comparison::Different));
        // 指定した状態のファイルだけを含む
        options.show_same = false;
        let mut top = scan("", HashSet::new(), &options);
        // フォルダの内容は先読みされる
        let sub = top.dirs[0].1.take().unwrap();
        let shown: Vec<_> = names(top).into_iter().map(|(name, _)| name).collect();
        assert_eq!(shown, ["05", "new"]);

        // リンクの先は先読みしない
        let sub = context.block_on(sub).unwrap();
        let read_ahead: Vec<_> = sub.dirs.iter().map(|(_, dir)| dir.is_some()).collect();
        assert_eq!(read_ahead, [true, false]);
        assert_eq!(sub.errors, [(1, "broken: Dangling symlink".to_string())]);
        assert!(sub.files.is_empty());
        // 既にたどったリンクは除外する
        let again = scan("sub", sub.links.into_iter().collect(), &options);
        assert_eq!((again.dirs.len(), again.errors.len()), (1, 0));
        // 片方にだけ存在するフォルダと、どちらにも存在しないフォルダ
        fs::create_dir(roots[0].join("only")).unwrap();
        assert_eq!(scan("only", HashSet::new(), &options).present, 1);
        assert_eq!(scan("none", HashSet::new(), &options).present, 0);
    }

    #[test]
    fn shallow_comparison() {
        let stat = |size, mtime_ns| Stat { size, mtime_ns };
        let second = 1_000_000_000;
        assert!(stat(1, 10).shallow_equal(stat(1, 90), 100));
        assert!(!stat(1, 10).shallow_equal(stat(1, 110), 100));
        assert!(!stat(1, 10).shallow_equal(stat(2, 10), 100));
        assert!(stat(1, 0).shallow_equal(stat(1, 1_900_000_000), 2 * second));
        assert!(stat(1, 0).shallow_equal(stat(1, 1 << 80), -1));
    }

    #[test]
    fn name_matching() {
        let mut listing = Listing::new(2, true, true);
        listing.add(0, "File".into());
        listing.add(1, "file".into());
        listing.add(1, "FILE".into());
        listing.add(0, "e\u{301}".into());
        listing.add(1, "\u{e9}".into());
        listing.add(1, "only ".into());
        listing.add(0, "only".into());
        assert_eq!(
            listing.rows(),
            [
                ["File", "file"],
                ["e\u{301}", "\u{e9}"],
                ["only", "only"],
                ["only ", "only "]
            ]
        );
        assert_eq!(listing.shadowed, [(1, "FILE".into(), "file".into())]);
        assert_eq!(listing.whitespace, [(0, "only".into())]);
    }

    // 不正なバイトは Python のエラー表示と同じ表記にし、失敗した複製は場所を示す
    #[test]
    fn error_messages() {
        assert_eq!(escape_invalid(OsStr::new("あa")), "あa");
        let name = OsStr::from_bytes(b"bad\xff\x80.txt");
        assert_eq!(escape_invalid(name), r"bad\xed\xb3\xbf\xed\xb2\x80.txt");

        let dir = TempDir::new("copy-error");
        let (source, target) = (dir.0.join("missing"), dir.0.join("target"));
        let message = format!("No such file or directory: '{}'", source.display());
        assert_eq!(copy_file(&source, &target), Err(message));
    }

    // 更新日時と権限を維持し、複製先だけにあるファイルとリンクの種類も維持する
    #[test]
    fn copying() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("copy");
        let source = dir.0.join("source");
        let target = dir.0.join("target");
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir_all(target.join("sub")).unwrap();
        fs::write(source.join("sub/file"), "new").unwrap();
        fs::set_permissions(source.join("sub/file"), fs::Permissions::from_mode(0o750)).unwrap();
        fs::write(target.join("sub/file"), "old contents").unwrap();
        fs::write(target.join("sub/other"), "kept").unwrap();
        symlink("sub/file", source.join("link")).unwrap();
        symlink("elsewhere", target.join("link")).unwrap();

        copy_tree(&source, &target).unwrap();
        assert_eq!(fs::read_to_string(target.join("sub/file")).unwrap(), "new");
        assert_eq!(
            fs::read_to_string(target.join("sub/other")).unwrap(),
            "kept"
        );
        assert_eq!(
            fs::read_link(target.join("link")).unwrap(),
            Path::new("sub/file")
        );
        let stats = ["source", "target"].map(|name| {
            let metadata = fs::metadata(dir.0.join(name).join("sub/file")).unwrap();
            (Stat::new(&metadata), metadata.mode())
        });
        assert_eq!(stats[0], stats[1]);
    }
}
