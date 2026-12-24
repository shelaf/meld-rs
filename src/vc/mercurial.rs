// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/mercurial.py を Rust へ移植したもの

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use super::{Action, Backend, Cache, Task, Vc, lines, run_silently, to_path};
use crate::tree::FileState;

pub struct Mercurial;

fn parse_status(line: &[u8]) -> Option<(FileState, PathBuf)> {
    let (&status, rest) = line.split_first()?;
    let state = match status {
        b'A' => FileState::New,
        b'C' => FileState::Normal,
        b'!' => FileState::Missing,
        b'I' => FileState::Ignored,
        b'M' => FileState::Modified,
        b'R' => FileState::Removed,
        _ => FileState::Unversioned,
    };
    Some((state, to_path(rest.strip_prefix(b" ")?)))
}

impl Backend for Mercurial {
    fn name(&self) -> &'static str {
        "Mercurial"
    }

    fn command(&self) -> &'static str {
        "hg"
    }

    fn folder(&self) -> &'static str {
        ".hg"
    }

    fn is_valid(&self, location: &Path) -> bool {
        run_silently(&["hg", "root"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, path: &Path, cache: &mut Cache) -> io::Result<()> {
        for line in lines(&vc.run(&["hg", "status", "-A"], &[path])?) {
            // 複製元のファイル名は、状態を示す文字のない行に出力される
            if let Some((state, name)) = parse_status(line).filter(|_| line[0] != b' ') {
                cache.set(vc.location.join(name), state);
            }
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        let (args, files): (&[&str], _) = match action {
            Action::Commit(message) => (&["hg", "commit", "-m", message], files),
            Action::Update => (&["hg", "pull", "-u"], &[][..]),
            Action::Add => (&["hg", "add"], files),
            Action::Remove => (&["hg", "rm"], files),
            Action::Revert => (&["hg", "revert"], files),
            Action::Push | Action::Resolve | Action::Unstage => return Vec::new(),
        };
        vec![Task::new(args, files, &vc.root)]
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        vec!["hg".into(), "cat".into(), vc.relative_to_root(path).into()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let parse = |line: &str| parse_status(line.as_bytes()).unwrap();
        assert_eq!(parse("M a b"), (FileState::Modified, "a b".into()));
        assert_eq!(parse("! dir/x"), (FileState::Missing, "dir/x".into()));
        assert_eq!(parse("? new"), (FileState::Unversioned, "new".into()));
    }
}
