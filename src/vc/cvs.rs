// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/cvs.py を Rust へ移植したもの

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use gtk::glib;

use super::{Action, Backend, Cache, Task, Vc, run_silently};
use crate::tree::FileState;

pub struct Cvs;

/// CVSNT がある場合は、互換性のある cvs の代わりに使用する
static COMMAND: LazyLock<&str> = LazyLock::new(|| match glib::find_program_in_path("cvsnt") {
    Some(_) => "cvsnt",
    None => "cvs",
});

/// cvs status の出力と同じく、各フォルダの直下のファイルを、サブフォルダの内容より先に返す
fn list_files(path: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    if !path.is_dir() {
        files.push(path.into());
        return Ok(());
    }
    let mut folders = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            files.push(entry.path());
        } else if entry.file_name() != "CVS" {
            folders.push(entry.path());
        }
    }
    folders
        .iter()
        .try_for_each(|folder| list_files(folder, files))
}

/// File: name            Status: Up-to-date
fn parse_status(line: &str) -> Option<(&str, FileState)> {
    let (name, status) = line.strip_prefix("File:")?.rsplit_once("Status:")?;
    // 作業コピーに存在しないファイルの名前には、no file が付加される
    let name = name.trim();
    let state = match status.trim() {
        "Locally Added" => FileState::New,
        "Up-to-date" => FileState::Normal,
        "Locally Modified" => FileState::Modified,
        "Locally Removed" => FileState::Removed,
        _ => FileState::Unversioned,
    };
    Some((name.strip_prefix("no file ").unwrap_or(name), state))
}

impl Backend for Cvs {
    fn name(&self) -> &'static str {
        "CVS"
    }

    fn command(&self) -> &'static str {
        *COMMAND
    }

    fn folder(&self) -> &'static str {
        "CVS"
    }

    // すべてのフォルダに管理用のフォルダがあるため、親をたどる必要がない
    fn find_root(&self, location: &Path) -> Option<PathBuf> {
        location.join("CVS").is_dir().then(|| location.into())
    }

    fn is_valid(&self, location: &Path) -> bool {
        // cvs ls は 1.12 以降にしか存在しない
        run_silently(&[*COMMAND, "-Q", "status", "-l"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, path: &Path, cache: &mut Cache) -> io::Result<()> {
        let mut files = Vec::new();
        list_files(path, &mut files)?;
        if files.is_empty() {
            return Ok(());
        }
        let relative: Vec<&Path> = files.iter().map(|file| vc.relative_to_root(file)).collect();
        let output = vc.run(&[*COMMAND, "-Q", "status"], &relative)?;
        let output = String::from_utf8_lossy(&output);
        // 出力にはフォルダ名が含まれないため、指定した順序で対応付ける
        let statuses = output.lines().filter_map(parse_status);
        for (file, (name, state)) in files.into_iter().zip(statuses) {
            if file
                .file_name()
                .is_none_or(|known| known.to_string_lossy() != name)
            {
                let message = format!("CVS status for {} does not match {name}", file.display());
                return Err(io::Error::other(message));
            }
            cache.set(file, state);
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        let mut parents = Vec::new();
        let (args, files): (&[&str], _) = match action {
            Action::Commit(message) => (&[*COMMAND, "commit", "-m", message], files),
            Action::Update => (&[*COMMAND, "update"], &[][..]),
            Action::Add => {
                // 親フォルダが追加されていない場合は、先に追加する必要がある
                for file in files {
                    let folders: Vec<_> = file
                        .ancestors()
                        .take_while(|path| path.starts_with(&vc.root) && **path != vc.root)
                        .map(Path::to_path_buf)
                        .collect();
                    parents.extend(folders.into_iter().rev());
                }
                (&[*COMMAND, "add"], parents.as_slice())
            }
            Action::Remove => (&[*COMMAND, "remove", "-f"], files),
            Action::Revert => (&[*COMMAND, "update", "-C"], files),
            Action::Push | Action::Resolve | Action::Unstage => return Vec::new(),
        };
        vec![Task::new(args, files, &vc.root)]
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = [*COMMAND, "-q", "update", "-p"].map(OsString::from).into();
        args.push(vc.relative_to_root(path).into());
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let line = "File: a b.txt         \tStatus: Locally Modified";
        assert_eq!(parse_status(line), Some(("a b.txt", FileState::Modified)));
        let line = "File: no file gone    \tStatus: Locally Removed";
        assert_eq!(parse_status(line), Some(("gone", FileState::Removed)));
        assert_eq!(parse_status("   Working revision:\t1.1"), None);
    }
}
