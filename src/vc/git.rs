// SPDX-License-Identifier: BSD-2-Clause
// Copyright (C) 2002-2005 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2005 Aaron Bentley <aaron.bentley@utoronto.ca>
// Copyright (C) 2007 José Fonseca <j_r_fonseca@yahoo.co.uk>
// Copyright (C) 2010-2015 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/vc/git.py を Rust へ移植したもの

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use gettextrs::{gettext, ngettext};

use super::{Action, Backend, Cache, Conflict, Task, Vc, Version};
use super::{command, lines, output_quietly, run_silently, to_path, write_temporary};
use crate::tree::FileState;

pub struct Git;

/// git diff-index と git diff-files の出力の1行
#[derive(Debug, PartialEq, Eq)]
struct Change {
    modes: [String; 2],
    is_unstaged: bool,
    state: FileState,
    path: PathBuf,
}

/// 特殊な文字を含むパスは、引用符で囲まれ、C 言語の形式でエスケープされる
fn unquote(name: &[u8]) -> PathBuf {
    let Some(quoted) = name
        .strip_prefix(b"\"")
        .and_then(|name| name.strip_suffix(b"\""))
    else {
        return to_path(name);
    };
    let mut result = Vec::new();
    let mut rest = quoted;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'\\' {
            result.push(byte);
            continue;
        }
        let digits = rest
            .iter()
            .take(3)
            .take_while(|b| (b'0'..=b'7').contains(*b))
            .count();
        if digits > 0 {
            let value = rest[..digits]
                .iter()
                .fold(0, |value, b| value * 8 + u32::from(b - b'0'));
            result.push(value as u8);
            rest = &rest[digits..];
            continue;
        }
        let Some((&escaped, tail)) = rest.split_first() else {
            break;
        };
        rest = tail;
        result.push(match escaped {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            other => other,
        });
    }
    to_path(&result)
}

fn parse_change(line: &[u8]) -> Option<Change> {
    let tab = line.iter().position(|b| *b == b'\t')?;
    let info = std::str::from_utf8(line[..tab].strip_prefix(b":")?).ok()?;
    let [old_mode, new_mode, _, new_hash, status] = info.split(' ').collect::<Vec<_>>()[..] else {
        return None;
    };
    Some(Change {
        modes: [old_mode.into(), new_mode.into()],
        is_unstaged: new_hash.bytes().all(|b| b == b'0'),
        state: match status {
            "A" => FileState::New,
            "D" => FileState::Removed,
            "M" | "T" => FileState::Modified,
            "U" => FileState::Conflict,
            _ => FileState::Unversioned,
        },
        path: unquote(&line[tab + 1..]),
    })
}

/// 競合する部分を、共通の祖先の内容に置き換える
fn base_from_diff3(merged: &[u8]) -> Vec<u8> {
    const MARKER: &[u8] = b"==== BASE ====\n";
    let lines: Vec<&[u8]> = merged.split_inclusive(|b| *b == b'\n').collect();
    let mut result = Vec::new();
    let mut index = 0;
    while let Some(line) = lines.get(index) {
        let find = |start: usize, marker: u8| {
            let is_marker = |line: &&[u8]| line.starts_with(&[marker; 7]);
            Some(start + lines.get(start..)?.iter().position(is_marker)?)
        };
        let conflict = line.starts_with(b"<<<<<<<").then(|| {
            let base = find(index + 1, b'|')?;
            let remote = find(base + 1, b'=')?;
            Some((base, remote, find(remote + 1, b'>')?))
        });
        let Some((base, remote, end)) = conflict.flatten() else {
            result.extend_from_slice(line);
            index += 1;
            continue;
        };
        result.extend_from_slice(MARKER);
        result.extend(lines[base + 1..remote].concat());
        result.extend_from_slice(MARKER);
        index = end + 1;
    }
    result
}

impl Git {
    /// インデックスと HEAD、作業コピーとインデックスのそれぞれの差異
    fn changes(vc: &Vc, path: &Path) -> io::Result<Vec<Change>> {
        // 更新日時だけが変化したファイルを、変更とみなさないようにする
        let mut refresh = command(&["git", "update-index", "--refresh"], &vc.location)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let start = Instant::now();
        while refresh.try_wait()?.is_none() {
            if start.elapsed() > Duration::from_secs(5) {
                refresh.kill()?;
                refresh.wait()?;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let mut output = vc.run(
            &["git", "diff-index", "--cached", "HEAD", "--relative", "--"],
            &[path],
        )?;
        output.extend(vc.run(&["git", "diff-files", "-0", "--relative", "--"], &[path])?);
        Ok(lines(&output).filter_map(parse_change).collect())
    }

    /// 各ブランチにある、リモートに送信していないコミットの数
    fn unpushed(vc: &Vc) -> io::Result<Vec<usize>> {
        let format = "--format=%(refname:short) %(upstream:short)";
        let branches = vc.run(&["git", "for-each-ref", format, "refs/heads"], &[])?;
        String::from_utf8_lossy(&branches)
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(_, upstream)| !upstream.is_empty())
            .map(|(branch, upstream)| {
                let args = ["git", "rev-list", branch, &format!("^{upstream}"), "--"];
                Ok(lines(&output_quietly(&args, &vc.location)?).count())
            })
            .collect()
    }

    fn stage(vc: &Vc, path: &Path, stage: u8) -> io::Result<Vec<u8>> {
        let mut object = OsString::from(format!(":{stage}:"));
        object.push(vc.relative_to_root(path));
        output_quietly(&["git".into(), "show".into(), object], &vc.root)
    }

    fn merged(vc: &Vc, path: &Path) -> io::Result<Vec<u8>> {
        // 番号は git show の引数。ローカル、共通の祖先、リモートの順に渡す
        let files = [2, 1, 3]
            .into_iter()
            .map(|stage| write_temporary("", path, &Self::stage(vc, path, stage)?))
            .collect::<io::Result<Vec<_>>>()?;
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let merged = vc.run(&["git", "merge-file", "-p", "--diff3"], &paths)?;
        for file in files {
            fs::remove_file(file)?;
        }
        Ok(base_from_diff3(&merged))
    }
}

impl Backend for Git {
    fn name(&self) -> &'static str {
        "Git"
    }

    fn command(&self) -> &'static str {
        "git"
    }

    fn folder(&self) -> &'static str {
        ".git"
    }

    fn find_root(&self, location: &Path) -> Option<PathBuf> {
        // worktree や submodule では、.git がファイルになる
        location
            .ancestors()
            .find(|path| path.join(".git").exists())
            .map(Path::to_path_buf)
    }

    fn is_valid(&self, location: &Path) -> bool {
        run_silently(&["git", "branch"], location).unwrap_or(false)
    }

    fn read_states(&self, vc: &Vc, path: &Path, cache: &mut Cache) -> io::Result<()> {
        let mut details: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let (mut staged, mut unstaged) = (BTreeSet::new(), HashSet::new());
        for change in Self::changes(vc, path)? {
            let path = vc.location.join(change.path);
            cache.set(path.clone(), change.state);
            let [old_mode, new_mode] = change.modes;
            if old_mode != new_mode {
                let message = gettext("Mode changed from {old_mode} to {new_mode}")
                    .replace("{old_mode}", &old_mode)
                    .replace("{new_mode}", &new_mode);
                details.entry(path.clone()).or_default().push(message);
            }
            if change.is_unstaged {
                unstaged.insert(path);
            } else {
                staged.insert(path);
            }
        }
        for path in staged {
            let is_partial = unstaged.contains(&path);
            let message = if is_partial {
                gettext("Partially staged")
            } else {
                gettext("Staged")
            };
            details.entry(path).or_default().push(message);
        }
        cache.details.extend(
            details
                .into_iter()
                .map(|(path, texts)| (path, texts.join("; "))),
        );

        let ignored = [
            "git",
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--",
        ];
        let unversioned = ["git", "ls-files", "--others", "--exclude-standard", "--"];
        for (args, state) in [
            (ignored.as_slice(), FileState::Ignored),
            (&unversioned, FileState::Unversioned),
        ] {
            for name in lines(&vc.run(args, &[path])?) {
                cache.set(vc.location.join(unquote(name)), state);
            }
        }
        Ok(())
    }

    fn tasks(&self, vc: &Vc, action: Action, files: &[PathBuf]) -> Vec<Task> {
        let task = |args: &[&str], files: &[PathBuf]| Task::new(args, files, &vc.root);
        match action {
            Action::Commit(message) => vec![task(&["git", "commit", "-m", message], files)],
            Action::Update => vec![task(&["git", "pull"], &[])],
            Action::Push => vec![task(&["git", "push"], &[])],
            Action::Add | Action::Resolve => vec![task(&["git", "add"], files)],
            Action::Remove => vec![task(&["git", "rm", "-r"], files)],
            Action::Unstage => vec![task(&["git", "restore", "--staged"], files)],
            Action::Revert => {
                // 削除されたファイルは、インデックスにも存在しないことがある
                let (existing, missing): (Vec<_>, Vec<_>) =
                    files.iter().cloned().partition(|file| file.exists());
                [
                    (vec!["git", "checkout"], existing),
                    (vec!["git", "checkout", "HEAD"], missing),
                ]
                .into_iter()
                .filter(|(_, files)| !files.is_empty())
                .map(|(args, files)| task(&args, &files))
                .collect()
            }
        }
    }

    fn show_args(&self, vc: &Vc, path: &Path) -> Vec<OsString> {
        let mut object = OsString::from("HEAD:");
        object.push(vc.relative_to_root(path));
        vec!["git".into(), "cat-file".into(), "blob".into(), object]
    }

    fn conflict_file(&self, vc: &Vc, path: &Path, side: Conflict) -> Option<io::Result<Version>> {
        let (contents, label) = match side {
            Conflict::Merged => (Self::merged(vc, path), "-merged"),
            Conflict::Local => (Self::stage(vc, path, 2), "-local"),
            Conflict::Remote => (Self::stage(vc, path, 3), "-remote"),
        };
        let file = contents.and_then(|contents| write_temporary(label, path, &contents));
        Some(file.map(|path| Version {
            path,
            is_temporary: true,
        }))
    }

    fn files_to_commit(&self, vc: &Vc, paths: &[PathBuf]) -> Option<Vec<String>> {
        let mut files = BTreeSet::new();
        for path in paths {
            if !path.is_dir() {
                files.insert(path.clone());
                continue;
            }
            let changes = Self::changes(vc, path).ok()?;
            files.extend(
                changes
                    .into_iter()
                    .map(|change| vc.location.join(change.path)),
            );
        }
        let name = |path: &PathBuf| vc.relative_to_root(path).to_string_lossy().into_owned();
        Some(files.iter().map(name).collect())
    }

    fn commit_message(&self, vc: &Vc) -> Option<String> {
        let output = vc
            .run(&["git", "rev-parse", "--git-path", "MERGE_MSG"], &[])
            .ok()?;
        let path = vc.location.join(to_path(output.strip_suffix(b"\n")?));
        let message = fs::read(path).ok()?;
        let message = String::from_utf8_lossy(&message);
        let lines: Vec<&str> = message
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect();
        Some(lines.join("\n"))
    }

    fn push_summary(&self, vc: &Vc) -> String {
        let counts = Self::unpushed(vc).unwrap_or_default();
        let commits: usize = counts.iter().sum();
        let branches = counts.iter().filter(|count| **count > 0).count();
        if commits == 0 {
            return String::new();
        }
        let format = |one, many, count: usize| {
            ngettext(one, many, count as u32).replace("%d", &count.to_string())
        };
        let commits = format("%d unpushed commit", "%d unpushed commits", commits);
        if branches == 1 {
            return commits;
        }
        gettext("{unpushed_commits} in {unpushed_branches}")
            .replace("{unpushed_commits}", &commits)
            .replace(
                "{unpushed_branches}",
                &format("%d branch", "%d branches", branches),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_paths() {
        assert_eq!(unquote(b"plain name"), Path::new("plain name"));
        assert_eq!(
            unquote(br#""\343\201\202\t\"\\.txt""#),
            Path::new("あ\t\"\\.txt")
        );
    }

    #[test]
    fn change_lines() {
        let line = b":100644 100755 1234567 0000000 M\tdir/a b";
        let change = parse_change(line).unwrap();
        assert_eq!(change.modes, ["100644", "100755"]);
        assert_eq!(
            (change.is_unstaged, change.state),
            (true, FileState::Modified)
        );
        assert_eq!(change.path, Path::new("dir/a b"));
        assert_eq!(parse_change(b"unmerged"), None);
    }

    #[test]
    fn conflicts_become_base() {
        let merged = b"a\n<<<<<<< local\nl\n||||||| base\nb1\nb2\n=======\nr\n>>>>>>> remote\nz\n";
        assert_eq!(
            base_from_diff3(merged),
            b"a\n==== BASE ====\nb1\nb2\n==== BASE ====\nz\n"
        );
        assert_eq!(base_from_diff3(b"<<<<<<< x\ny"), b"<<<<<<< x\ny");
    }
}
