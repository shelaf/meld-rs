// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2011-2013, 2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/svn.py を Rust へ移植したもの

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use gettextrs::gettext;

use super::{Action, Backend, Cache, Conflict, Task, Vc, Version, run_silently};
use crate::tree::FileState;

pub struct Subversion;

#[derive(Debug, PartialEq, Eq)]
struct Status {
    path: String,
    item: String,
    revision: Option<String>,
}

fn unescape(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        result += &rest[..start];
        rest = &rest[start..];
        let Some(end) = rest.find(';') else { break };
        let entity = &rest[1..end];
        let number = entity
            .strip_prefix('#')
            .and_then(|number| match number.strip_prefix('x') {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => number.parse().ok(),
            });
        match entity {
            "amp" => result.push('&'),
            "lt" => result.push('<'),
            "gt" => result.push('>'),
            "quot" => result.push('"'),
            "apos" => result.push('\''),
            _ => result.extend(number.and_then(char::from_u32)),
        }
        rest = &rest[end + 1..];
    }
    result + rest
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut parts = tag.split('"');
    while let (Some(key), Some(value)) = (parts.next(), parts.next()) {
        if key.trim_end_matches('=').split_whitespace().next_back() == Some(name) {
            return Some(unescape(value));
        }
    }
    None
}

/// svn status --xml の出力から、属性だけを取り出す
///
/// svn が出力する属性値の中では、引用符と山括弧が必ずエスケープされている。
fn parse_statuses(xml: &str) -> Vec<Status> {
    let mut path = None;
    let mut statuses = Vec::new();
    for tag in xml.split('<').filter_map(|part| part.split('>').next()) {
        match tag.split_whitespace().next() {
            Some("entry") => path = attribute(tag, "path"),
            Some("wc-status") => {
                if let (Some(path), Some(item)) = (path.take(), attribute(tag, "item")) {
                    statuses.push(Status {
                        path,
                        item,
                        revision: attribute(tag, "revision"),
                    });
                }
            }
            _ => {}
        }
    }
    statuses
}

/// path の後に suffix と任意の文字列が続くファイル
fn siblings(path: &Path, suffix: &str) -> Vec<PathBuf> {
    let prefix = format!(
        "{}{suffix}",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    let entries = path.parent().and_then(|parent| fs::read_dir(parent).ok());
    let mut found: Vec<PathBuf> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    // リビジョン番号の桁数が異なる場合も、番号の順とする
    found.sort_by_key(|path| (path.as_os_str().len(), path.clone()));
    found
}

/// マージと更新では、競合時に作成されるファイルの名前が異なる
fn conflict_version(path: &Path, side: Conflict) -> Option<PathBuf> {
    if side == Conflict::Merged {
        return Some(path.into());
    }
    let is_local = side == Conflict::Local;
    if !siblings(path, ".working").is_empty() {
        let suffix = if is_local {
            ".merge-left.r"
        } else {
            ".merge-right.r"
        };
        return siblings(path, suffix).into_iter().next();
    }
    if is_local {
        return siblings(path, ".mine").into_iter().next();
    }
    siblings(path, ".r").into_iter().next_back()
}

impl Backend for Subversion {
    fn name(&self) -> &'static str {
        "Subversion"
    }

    fn command(&self) -> &'static str {
        "svn"
    }

    fn folder(&self) -> &'static str {
        ".svn"
    }

    fn is_valid(&self, location: &Path) -> bool {
        run_silently(&["svn", "info"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, path: &Path, cache: &mut Cache) -> io::Result<()> {
        let output = vc.run(&["svn", "status", "-v", "--xml"], &[path])?;
        for status in parse_statuses(&String::from_utf8_lossy(&output)) {
            let state = match status.item.as_str() {
                "added" => FileState::New,
                "normal" => FileState::Normal,
                "missing" => FileState::Missing,
                "ignored" => FileState::Ignored,
                "modified" => FileState::Modified,
                "deleted" => FileState::Removed,
                "conflicted" => FileState::Conflict,
                _ => FileState::Unversioned,
            };
            let path = vc.location.join(status.path);
            if let Some(revision) = status.revision {
                let text = gettext("Rev %s").replace("%s", &revision);
                cache.details.insert(path.clone(), text);
            }
            cache.set(path, state);
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        if let Action::Add = action {
            // 1.7 より前の Subversion では、フォルダは直接の親から追加する必要がある
            let (dirs, files): (Vec<_>, Vec<_>) = files.iter().partition(|path| path.is_dir());
            let files: Vec<PathBuf> = files.into_iter().filter(|p| p.is_file()).cloned().collect();
            let mut tasks: Vec<Task> = dirs
                .into_iter()
                .map(|dir| {
                    let parent = dir.parent().unwrap_or(dir);
                    Task::new(&["svn", "add"], std::slice::from_ref(dir), parent)
                })
                .collect();
            if !files.is_empty() {
                tasks.push(Task::new(&["svn", "add"], &files, &vc.location));
            }
            return tasks;
        }
        let (args, files): (&[&str], _) = match action {
            Action::Commit(message) => (&["svn", "commit", "-m", message], files),
            Action::Update => (&["svn", "update"], &[][..]),

            Action::Remove => (&["svn", "rm", "--force"], files),
            Action::Revert => (&["svn", "revert"], files),
            Action::Resolve => (&["svn", "resolve", "--accept=working"], files),
            Action::Add | Action::Push | Action::Unstage => return Vec::new(),
        };
        vec![Task::new(args, files, &vc.root)]
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        let mut args: Vec<OsString> = ["svn", "cat", "-r", "BASE"].map(OsString::from).into();
        args.push(vc.relative_to_root(path).into());
        args
    }

    fn conflict_file(&self, _vc: &Vc, path: &Path, side: Conflict) -> Option<io::Result<Version>> {
        let version = conflict_version(path, side);
        let version = version.map(|path| Version {
            path,
            is_temporary: false,
        });
        Some(version.ok_or_else(|| io::Error::other("No known conflict type found")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_xml() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<status><target path=".">
<entry
   path="a &amp; b&#x3042;.txt">
<wc-status
   item="modified"
   revision="12"
   props="none">
<commit revision="3"><author>x</author></commit>
</wc-status>
</entry>
<entry path="new"><wc-status item="unversioned" props="none"></wc-status></entry>
</target></status>"#;
        assert_eq!(
            parse_statuses(xml),
            [
                Status {
                    path: "a & bあ.txt".into(),
                    item: "modified".into(),
                    revision: Some("12".into())
                },
                Status {
                    path: "new".into(),
                    item: "unversioned".into(),
                    revision: None
                },
            ]
        );
    }
}
