// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2011-2014, 2018-2019, 2024 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/iohelpers.py と meld/externalhelpers.py を Rust へ移植したもの

use std::path::{Path, PathBuf};
use std::process::Command;

use gettextrs::gettext;
use gtk::{gio, glib, prelude::*};

use crate::archive;
use crate::dialogs;
use crate::settings::settings;

pub fn path_or_uri(file: &gio::File) -> String {
    file.path().map_or_else(
        || file.uri().into(),
        |path| path.to_string_lossy().into_owned(),
    )
}

pub fn is_directory(file: &gio::File) -> bool {
    file.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
        == gio::FileType::Directory
}

/// すべてのファイルを含む最も近いフォルダ
pub fn shared_parent(files: &[Option<gio::File>]) -> Option<gio::File> {
    let files: Vec<&gio::File> = files.iter().map(Option::as_ref).collect::<Option<_>>()?;
    let mut parent = files.first()?.parent();
    while let Some(current) = parent {
        if files
            .iter()
            .all(|file| current.relative_path(*file).is_some())
        {
            return Some(current);
        }
        parent = current.parent();
    }
    None
}

pub fn home_relative(file: &gio::File) -> String {
    let home = gio::File::for_path(glib::home_dir());
    match home.relative_path(file) {
        Some(path) => Path::new("~").join(path).to_string_lossy().into_owned(),
        None => file.parse_name().into(),
    }
}

/// 見出しに表示する短縮したパス
pub fn display_path(file: &gio::File, parent: Option<&gio::File>) -> String {
    if let Some((archive_name, relative)) = archive::location_in_archive(file) {
        return relative.map_or(archive_name.clone(), |path| {
            format!("{archive_name} — {}", path.display())
        });
    }
    parent
        .and_then(|parent| parent_relative(parent, file))
        .unwrap_or_else(|| home_relative(file))
}

/// 共通の親からの相対パスを、比較対象を区別できる部分だけに短縮する
///
/// 共通の親の直下にあるフォルダ名と、ファイルの直前のフォルダ名を残し、その間を省略する。
/// 直前のフォルダ名が src のように短い場合は、さらに1つ上も残す。
fn parent_relative(parent: &gio::File, file: &gio::File) -> Option<String> {
    let folder = file.parent()?;
    let relative = parent.relative_path(&folder);
    if relative.is_none() && !folder.equal(parent) {
        return None;
    }
    let is_root = parent.parent().is_none();
    let relative = relative.unwrap_or_default();
    let parts: Vec<String> = relative
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();

    let mut segments = Vec::new();
    if !is_root {
        segments.push("…".to_string());
    }
    match parts.as_slice() {
        [] if is_root => {}
        [] => segments.push(parent.basename()?.to_string_lossy().into_owned()),
        [base] => segments.push(base.clone()),
        [base, middle @ .., last] => {
            segments.push(base.clone());
            let kept = usize::from(!middle.is_empty() && last.chars().count() < 5);
            if middle.len() > kept {
                segments.push("…".to_string());
            }
            segments.extend_from_slice(&middle[middle.len() - kept..]);
            segments.push(last.clone());
        }
    }
    segments.push(file.basename()?.to_string_lossy().into_owned());
    let prefix = if is_root {
        home_relative(parent)
    } else {
        String::new()
    };
    Some(prefix + &segments.join("/"))
}

pub fn is_on_tmpfs(file: &gio::File) -> bool {
    let attribute = gio::FILE_ATTRIBUTE_FILESYSTEM_TYPE;
    let info = file.query_filesystem_info(attribute, gio::Cancellable::NONE);
    info.is_ok_and(|info| info.attribute_string(attribute).as_deref() == Some("tmpfs"))
}

/// 設定されたエディタの起動コマンド。{file} と {line} を置換する
fn editor_command(command: &str, path: &Path, line: usize) -> Option<Vec<String>> {
    let path = path.to_string_lossy().into_owned();
    if !command.contains("{file}") && !command.contains("{line}") {
        return Some(vec![command.to_string(), path]);
    }
    // 引用符の処理でパスが変化しないように、分割した後に置換する
    let words = glib::shell_parse_argv(command).ok()?;
    let replace = |word: std::ffi::OsString| {
        let word = word.to_string_lossy().replace("{line}", &line.to_string());
        word.replace("{file}", &path)
    };
    Some(words.into_iter().map(replace).collect())
}

/// エラー番号を除いた説明
pub fn error_text(error: &std::io::Error) -> String {
    let text = error.to_string();
    let number = error
        .raw_os_error()
        .map(|code| format!(" (os error {code})"));
    match number.and_then(|number| text.strip_suffix(&number)) {
        Some(text) => text.into(),
        None => text,
    }
}

fn parent_window(widget: &impl IsA<gtk::Widget>) -> Option<gtk::Window> {
    widget.root().and_downcast()
}

/// ファイルを含むフォルダをファイルマネージャで開く
pub fn open_parent(file: &gio::File, widget: &impl IsA<gtk::Widget>) {
    let launcher = gtk::FileLauncher::new(Some(file));
    let window = parent_window(widget);
    glib::spawn_future_local(async move {
        if let Err(e) = launcher
            .open_containing_folder_future(window.as_ref())
            .await
        {
            glib::g_warning!("meld", "{e}");
        }
    });
}

fn is_text(file: &gio::File) -> bool {
    let attribute = gio::FILE_ATTRIBUTE_STANDARD_CONTENT_TYPE;
    let info = file.query_info(
        attribute,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    );
    // 種類を判定できない場合はテキストとみなす
    info.ok()
        .and_then(|info| info.content_type())
        .is_none_or(|content_type| gio::content_type_is_a(&content_type, "text/plain"))
}

/// 既定のアプリケーション、または設定されたエディタで開く
pub fn open_external(file: &gio::File, line: usize, widget: &impl IsA<gtk::Widget>) {
    match file.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE) {
        gio::FileType::Directory => {
            open_parent(file, widget);
            return;
        }
        gio::FileType::Special => {
            let message =
                gettext("External opening of files of type “{file_type}” is not supported");
            dialogs::error(
                widget,
                &gettext("Unsupported file type"),
                &message.replace("{file_type}", "special"),
            );
            return;
        }
        _ => {}
    }
    let settings = settings();
    if is_text(file) && !settings.boolean("use-system-editor") {
        let command = settings.string("custom-editor-command");
        let arguments = file
            .path()
            .and_then(|path| editor_command(command.trim(), &path, line))
            .unwrap_or_default();
        if let Some((program, arguments)) = arguments.split_first() {
            match Command::new(program).args(arguments).spawn() {
                // 終了したエディタをゾンビプロセスとして残さない
                Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
                Err(e) => {
                    dialogs::error(
                        widget,
                        &gettext("Failed to launch custom editor"),
                        &error_text(&e),
                    );
                }
            }
            return;
        }
    }
    let launcher = gtk::FileLauncher::new(Some(file));
    let window = parent_window(widget);
    glib::spawn_future_local(async move {
        if let Err(e) = launcher.launch_future(window.as_ref()).await {
            glib::g_warning!("meld", "{e}");
        }
    });
}

/// ゴミ箱へ移動する。対応していない場合は、確認の上で完全に削除する。中止した場合は false
pub async fn trash_or_confirm(
    path: PathBuf,
    widget: &impl IsA<gtk::Widget>,
) -> Result<bool, String> {
    let file = gio::File::for_path(path);
    let Err(e) = file.trash_future(glib::Priority::DEFAULT).await else {
        return Ok(true);
    };
    // NFS では NOT_SUPPORTED ではなく FAILED が返される
    if !e.matches(gio::IOErrorEnum::NotSupported) && !e.matches(gio::IOErrorEnum::Failed) {
        return Err(e.message().to_string());
    }
    match file.query_file_type(
        gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
        gio::Cancellable::NONE,
    ) {
        gio::FileType::Directory => {
            return Err(gettext("Deleting remote folders is not supported"));
        }
        gio::FileType::Regular | gio::FileType::SymbolicLink => {}
        _ => return Err(gettext("Not a file or directory")),
    }
    let confirmed = dialogs::confirm(
        widget,
        &gettext("Delete Permanently?"),
        &gettext("“{}” can’t be put in the trash. Do you want to delete it permanently?")
            .replace("{}", &file.parse_name()),
        &gettext("_Delete Permanently"),
        true,
    )
    .await;
    if !confirmed {
        return Ok(false);
    }
    file.delete_future(glib::Priority::DEFAULT)
        .await
        .map_err(|e| e.message().to_string())?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative(parent: &str, file: &str) -> Option<String> {
        parent_relative(&gio::File::for_path(parent), &gio::File::for_path(file))
    }

    // 共通の親の直下と、ファイルの直前のフォルダを残して短縮する
    #[test]
    fn parent_relative_paths() {
        let cases = [
            ("/a", "/a/file", "…/a/file"),
            ("/a", "/a/b/file", "…/b/file"),
            ("/a", "/a/b/longer/file", "…/b/longer/file"),
            ("/a", "/a/b/c/longer/file", "…/b/…/longer/file"),
            ("/a", "/a/b/c/src/file", "…/b/c/src/file"),
            ("/a", "/a/b/c/d/src/file", "…/b/…/d/src/file"),
            ("/", "/file", "/file"),
            ("/", "/a/file", "/a/file"),
        ];
        for (parent, file, expected) in cases {
            assert_eq!(relative(parent, file).as_deref(), Some(expected), "{file}");
        }
        assert_eq!(relative("/a", "/b/file"), None);
    }

    #[test]
    fn common_parent() {
        let shared = |paths: &[&str]| {
            let files: Vec<_> = paths.iter().map(|p| Some(gio::File::for_path(p))).collect();
            shared_parent(&files).and_then(|file| file.path())
        };
        assert_eq!(shared(&["/a/b/c"]), Some("/a/b".into()));
        assert_eq!(shared(&["/a/b/c", "/a/d/c"]), Some("/a".into()));
        assert_eq!(shared(&["/a/b", "/c/d", "/a/b"]), Some("/".into()));
        assert_eq!(shared(&[]), None);
        assert!(shared_parent(&[Some(gio::File::for_path("/a/b")), None]).is_none());
    }

    // 空白や引用符を含むパスも、1つの引数として渡す
    #[test]
    fn editor_commands() {
        let command = |c: &str| editor_command(c, Path::new("/a b/it's"), 5).unwrap();
        assert_eq!(command("gedit"), ["gedit", "/a b/it's"]);
        assert_eq!(
            command("gedit +{line} {file}"),
            ["gedit", "+5", "/a b/it's"]
        );
        assert_eq!(
            command("'my editor' {file}:{line}"),
            ["my editor", "/a b/it's:5"]
        );
    }
}
