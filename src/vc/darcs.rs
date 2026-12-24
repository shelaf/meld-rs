// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2010-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2016 Guillaume Hoffmann <guillaumh@gmail.com>
// Meld の meld/vc/darcs.py を Rust へ移植したもの

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use super::{Action, Backend, Cache, Task, Vc, lines, output_quietly, run_silently, to_path};
use crate::tree::FileState;

pub struct Darcs;

fn parse_status(line: &[u8]) -> Option<(&[u8], PathBuf)> {
    let space = line.iter().position(|b| *b == b' ')?;
    // "What's new in ..." などの見出しを除く
    let is_status = matches!(
        &line[..space],
        b"a" | b"A" | b"M" | b"M!" | b"R" | b"F" | b"T"
    );
    let path = to_path(&line[space + 1..]);
    let path = path
        .strip_prefix(".")
        .map(Path::to_path_buf)
        .unwrap_or(path);
    is_status.then(|| (&line[..space], path))
}

/// --machine-readable に対応する 2.10.3 以降であるかどうか
fn is_supported(version: &str) -> bool {
    let numbers = version.split(' ').next().unwrap_or_default().split('.');
    let numbers: Vec<u32> = numbers.map_while(|number| number.parse().ok()).collect();
    numbers.as_slice() >= [2, 10, 3].as_slice()
}

impl Backend for Darcs {
    fn name(&self) -> &'static str {
        "Darcs"
    }

    fn command(&self) -> &'static str {
        "darcs"
    }

    fn folder(&self) -> &'static str {
        "_darcs"
    }

    fn is_installed(&self) -> bool {
        output_quietly(&["darcs", "--version"], Path::new("/"))
            .is_ok_and(|version| is_supported(&String::from_utf8_lossy(&version)))
    }

    fn is_valid(&self, location: &Path) -> bool {
        run_silently(&["darcs", "show", "repo", "--no-files"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, _path: &Path, cache: &mut Cache) -> io::Result<()> {
        // 状態は常に全体を取得するため、以前の結果は不要
        *cache = Cache::default();
        let args = ["darcs", "whatsnew", "-sl", "--machine-readable"];
        let output = output_quietly(&args, &vc.root)?;
        let mut old_name = None;
        for (status, name) in lines(&output).filter_map(parse_status) {
            let path = vc.root.join(&name);
            let state = match status {
                b"A" => FileState::New,
                b"M" => FileState::Modified,
                b"M!" => FileState::Conflict,
                b"R" => FileState::Removed,
                b"F" => FileState::NonExist,
                b"T" => FileState::Renamed,
                _ => FileState::Unversioned,
            };
            if state == FileState::NonExist {
                old_name = Some(name);
            } else if let Some(old) = old_name.take_if(|_| state == FileState::Renamed) {
                let details = format!("{} ➡ {}", old.display(), name.display());
                cache.details.insert(path.clone(), details);
                cache.renames.insert(path.clone(), vc.root.join(old));
            }
            cache.set(path, state);
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        let (args, files): (&[&str], _) = match action {
            Action::Commit(message) => (&["darcs", "record", "-a", "-m", message], &[][..]),
            Action::Update => (&["darcs", "pull", "-a"], &[][..]),
            Action::Push => (&["darcs", "push", "-a"], &[][..]),
            Action::Add => (&["darcs", "add", "-r"], files),
            Action::Remove => (&["darcs", "remove", "-r"], files),
            Action::Revert => (&["darcs", "revert", "-a"], files),
            Action::Resolve | Action::Unstage => return Vec::new(),
        };
        vec![Task::new(args, files, &vc.root)]
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        // 記録済みの内容は、変更前の名前でのみ取得できる
        let old = vc.cache.borrow().renames.get(path).cloned();
        let path = old.as_deref().unwrap_or(path);
        let mut args: Vec<OsString> = ["darcs", "show", "contents"].map(OsString::from).into();
        args.push(vc.relative_to_root(path).into());
        args
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        assert_eq!(
            parse_status(b"M! ./a b"),
            Some((b"M!".as_slice(), "a b".into()))
        );
        assert_eq!(parse_status(b"What's new in foo:"), None);
    }

    #[test]
    fn versions() {
        assert!(is_supported("2.10.3 (release)"));
        assert!(is_supported("2.16.5 (release)"));
        assert!(!is_supported("2.10.2 (release)"));
        assert!(!is_supported("unknown"));
    }
}
