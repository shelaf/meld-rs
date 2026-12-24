// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/dirdiff.py と meld/misc.py のファイル処理を Rust へ移植したもの

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{FileTypeExt, MetadataExt, symlink};
use std::path::{Path, PathBuf};

use fancy_regex::Regex;
use gtk::{gio, glib, prelude::*};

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

thread_local! {
    static CACHE: RefCell<HashMap<CacheKey, (Vec<Stat>, Comparison)>> = RefCell::default();
}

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
    let cached = CACHE.with_borrow(|cache| {
        cache
            .get(&key)
            .filter(|(cached, _)| *cached == stats)
            .map(|(_, result)| *result)
    });
    if let Some(result) = cached {
        return result;
    }
    let result = compare_contents(paths, same_size, need_contents, filters, options);
    // 読み取りの失敗は一時的な場合があるため、保存しない
    let Ok(result) = result else {
        return Comparison::Error;
    };
    CACHE.with_borrow_mut(|cache| cache.insert(key, (stats, result)));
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
    pub whitespace: Vec<String>,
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
            self.whitespace.push(name.clone());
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

/// 属性の複製に対応しないファイルシステムがあるため、その失敗は無視する
fn copy_attributes(source: &Path, target: &Path) {
    let source = gio::File::for_path(source);
    let result = source.copy_attributes(
        &gio::File::for_path(target),
        gio::FileCopyFlags::NONE,
        gio::Cancellable::NONE,
    );
    if let Err(e) = result {
        glib::g_debug!("meld", "{e}");
    }
}

fn copy_link(source: &Path, target: &Path) -> io::Result<()> {
    if target
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_dir())
    {
        fs::remove_file(target)?;
    }
    symlink(fs::read_link(source)?, target)
}

/// シンボリックリンクは、リンクのまま複製する
pub fn copy_file(source: &Path, target: &Path) -> io::Result<()> {
    if source.is_symlink() {
        return copy_link(source, target);
    }
    let file_type = source.metadata()?.file_type();
    if file_type.is_fifo() || file_type.is_socket() || !file_type.is_file() {
        return Err(io::Error::other("Not a file"));
    }
    // fs::copy は、権限を変更できないファイルシステムで失敗する
    io::copy(&mut File::open(source)?, &mut File::create(target)?)?;
    copy_attributes(source, target);
    Ok(())
}

/// 複製先に既にあるファイルのうち、複製元にないものは残す
pub fn copy_tree(source: &Path, target: &Path) -> io::Result<()> {
    if source.is_symlink() {
        return copy_link(source, target);
    }
    if !source.is_dir() {
        return copy_file(source, target);
    }
    if !target.is_dir() {
        fs::create_dir(target)?;
    }
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        copy_tree(&entry.path(), &target.join(entry.file_name()))?;
    }
    copy_attributes(source, target);
    Ok(())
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
        assert_eq!(listing.whitespace, ["only"]);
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
