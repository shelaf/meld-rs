// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2005 Aaron Bentley <aaron.bentley@utoronto.ca>
// Copyright (C) 2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/bzr.py を Rust へ移植したもの

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use super::{Action, Backend, Cache, Conflict, Task, Vc, Version, output, run_silently};
use crate::tree::FileState;

pub struct Bazaar;

#[derive(Debug, PartialEq, Eq)]
struct Status {
    state: FileState,
    path: String,
    old_path: Option<String>,
    is_mode_changed: bool,
}

/// 3文字の状態と、ファイル名からなる行を解析する
fn parse_status(line: &str) -> Option<Status> {
    let (codes, name) = (line.get(..3)?, line.get(4..)?.trim());
    let mut codes = codes.chars();
    let (first, second, third) = (codes.next()?, codes.next()?, codes.next()?);
    if !" +-R?XCP".contains(first) || !" NDKM".contains(second) || !" */@".contains(third) {
        return None;
    }
    let states = [
        match first {
            'R' => Some(FileState::Renamed),
            'C' => Some(FileState::Conflict),
            _ => None,
        },
        match second {
            ' ' => Some(FileState::Normal),
            'N' => Some(FileState::New),
            'D' => Some(FileState::Removed),
            'M' => Some(FileState::Modified),
            _ => None,
        },
        (third != ' ').then_some(FileState::Modified),
    ];
    // 2文字目の空白は通常の状態を示すため、最大値では管理対象外と判定できない
    let state = match first {
        '?' => FileState::Unversioned,
        _ => states.into_iter().flatten().max().unwrap_or_default(),
    };
    let mut path = name;
    let mut old_path = None;
    if first == 'C'
        && let Some((_, conflicted)) = name.split_once("conflict in ")
    {
        path = conflicted;
    }
    if first == 'R'
        && let Some((old, new)) = name.split_once(" => ")
    {
        (old_path, path) = (Some(old.to_string()), new);
    }
    let path = path.trim_end_matches('/').to_string();
    Some(Status {
        state,
        path,
        old_path,
        is_mode_changed: third != ' ',
    })
}

/// === modified file 'name' (properties changed: -x to +x)
fn mode_change(diff: &str) -> Option<&str> {
    let header = diff.lines().next()?.strip_prefix("=== modified file '")?;
    Some(header.split_once("' ")?.1)
}

impl Backend for Bazaar {
    fn name(&self) -> &'static str {
        "Bazaar"
    }

    fn command(&self) -> &'static str {
        "bzr"
    }

    fn folder(&self) -> &'static str {
        ".bzr"
    }

    fn is_valid(&self, location: &Path) -> bool {
        run_silently(&["bzr", "root"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, _path: &Path, cache: &mut Cache) -> io::Result<()> {
        // 状態は常に全体を取得するため、以前の結果は不要
        *cache = Cache::default();
        let args = [
            "bzr",
            "--no-aliases",
            "--no-plugins",
            "status",
            "-S",
            "--no-pending",
        ];
        let statuses = output(&args, &vc.root)?;
        for status in String::from_utf8_lossy(&statuses)
            .lines()
            .filter_map(parse_status)
        {
            let path = vc.root.join(&status.path);
            let mut details = Vec::new();
            if let Some(old) = &status.old_path {
                details.push(format!("{old} ➡ {}", status.path));
                cache.renames.insert(path.clone(), vc.root.join(old));
            }
            if status.is_mode_changed {
                let args: [OsString; 3] = ["bzr".into(), "diff".into(), path.clone().into()];
                let diff = output(&args, &vc.root)?;
                details.extend(mode_change(&String::from_utf8_lossy(&diff)).map(str::to_string));
            }
            // 名前の変更と競合が同時にある場合は、同じファイルが2回出力される
            let state = cache
                .states
                .get(&path)
                .copied()
                .unwrap_or(status.state)
                .max(status.state);
            if !details.is_empty() {
                cache.details.insert(path.clone(), details.join(","));
            }
            cache.set(path, state);
        }
        for (new, old) in cache.renames.clone() {
            if let Some(state) = cache.states.remove(&old) {
                let state = cache.states.get(&new).copied().unwrap_or(state).max(state);
                cache.set(new, state);
            }
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        let (args, files): (&[&str], _) = match action {
            // マージのコミットでは、ファイルを指定できない
            Action::Commit(message) => (&["commit", "-m", message], &[][..]),
            Action::Update => (&["pull"], &[][..]),
            Action::Push => (&["push"], &[][..]),
            Action::Add => (&["add"], files),
            Action::Remove => (&["rm"], files),
            Action::Revert => (&["revert"], files),
            Action::Resolve => (&["resolve"], files),
            Action::Unstage => return Vec::new(),
        };
        let args = [&["bzr", "--no-aliases", "--no-plugins"], args].concat();
        vec![Task::new(&args, files, &vc.root)]
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        vec!["bzr".into(), "cat".into(), vc.relative_to_root(path).into()]
    }

    fn conflict_file(&self, vc: &Vc, path: &Path, side: Conflict) -> Option<io::Result<Version>> {
        let suffix = match side {
            Conflict::Merged => "",
            Conflict::Local => ".THIS",
            Conflict::Remote => ".OTHER",
        };
        let renamed = vc.cache.borrow().renames.get(path).cloned();
        let original = renamed
            .filter(|_| side != Conflict::Merged)
            .unwrap_or_else(|| path.into());
        let mut name = original.into_os_string();
        name.push(suffix);
        Some(Ok(Version {
            path: name.into(),
            is_temporary: false,
        }))
    }

    fn files_to_commit(&self, vc: &Vc, paths: &[PathBuf]) -> Option<Vec<String>> {
        use FileState::{Modified, New, Removed, Renamed};
        let cache = vc.cache.borrow();
        let mut files = BTreeSet::new();
        for path in paths {
            if !path.is_dir() {
                files.insert(path);
                continue;
            }
            let is_changed = |state| matches!(state, Modified | Renamed | New | Removed);
            let changed = cache.states.iter().filter(|(_, state)| is_changed(**state));
            files.extend(
                changed
                    .map(|(file, _)| file)
                    .filter(|file| file.starts_with(path)),
            );
        }
        let name = |path: &PathBuf| vc.relative_to_root(path).to_string_lossy().into_owned();
        Some(files.into_iter().map(name).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines() {
        let parse = |line: &str| {
            let status = parse_status(line).unwrap();
            (status.state, status.path, status.old_path)
        };
        assert_eq!(
            parse(" M  file"),
            (FileState::Modified, "file".into(), None)
        );
        assert_eq!(
            parse("?   dir/"),
            (FileState::Unversioned, "dir".into(), None)
        );
        assert_eq!(parse("+N  new"), (FileState::New, "new".into(), None));
        assert_eq!(
            parse("RM  old => new"),
            (FileState::Renamed, "new".into(), Some("old".into()))
        );
        assert_eq!(
            parse("C   Text conflict in f"),
            (FileState::Conflict, "f".into(), None)
        );
        assert_eq!(parse_status("working tree is out of date"), None);
        let diff = "=== modified file 'f' (properties changed: -x to +x)\n";
        assert_eq!(mode_change(diff), Some("(properties changed: -x to +x)"));
    }
}
