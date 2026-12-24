// SPDX-License-Identifier: GPL-2.0-or-later
// 実際のリポジトリを作成して検証する。コマンドがインストールされていない場合は省略する

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use meld::tree::FileState::{self, *};
use meld::vc::{self, Action, Conflict, Vc};

struct Repository(PathBuf);

impl Drop for Repository {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Repository {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("meld-vc-{name}-{}", std::process::id()));
        fs::create_dir_all(path.join("work")).unwrap();
        Self(path.canonicalize().unwrap())
    }

    fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.work().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// 競合のように、失敗が想定されるコマンドもあるため、終了コードは確認しない
    fn sh(&self, script: &str) {
        let output = Command::new("sh")
            .args(["-c", script])
            .current_dir(self.work())
            .env("R", &self.0)
            .output()
            .unwrap();
        if std::env::var_os("MELD_TEST_VERBOSE").is_some() {
            eprintln!("{script}\n{}", String::from_utf8_lossy(&output.stderr));
        }
    }

    fn open(&self, name: &str) -> Vc {
        let candidates = vc::candidates(&self.work());
        let vc = candidates
            .into_iter()
            .filter_map(|c| c.vc)
            .find(|vc| vc.name() == name);
        let vc = vc.unwrap();
        vc.refresh(None).unwrap();
        vc
    }

    fn run(&self, vc: &Vc, action: Action, names: &[&str]) {
        let files: Vec<PathBuf> = names.iter().map(|name| self.work().join(name)).collect();
        for task in vc.tasks(action, &files) {
            let output = Command::new(&task.args[0])
                .args(&task.args[1..])
                .current_dir(&task.dir)
                .output();
            let output = output.unwrap();
            let errors = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{:?}: {errors}", task.args);
        }
        vc.refresh(None).unwrap();
    }
}

fn is_installed(command: &str) -> bool {
    let is_found = Command::new(command).arg("--version").output().is_ok();
    if !is_found {
        eprintln!("{command} がインストールされていないため省略する");
    }
    is_found
}

/// 変更のないファイルを除く
fn states(vc: &Vc) -> BTreeMap<String, FileState> {
    let mut states = BTreeMap::new();
    let mut folders = vec![vc.location.clone()];
    while let Some(folder) = folders.pop() {
        for entry in vc.entries(&folder).unwrap() {
            if entry.is_dir {
                folders.push(entry.path.clone());
            }
            if entry.state != Normal {
                let name = entry.path.strip_prefix(&vc.location).unwrap();
                states.insert(name.to_string_lossy().into_owned(), entry.state);
            }
        }
    }
    states
}

fn expect(vc: &Vc, expected: &[(&str, FileState)]) {
    let expected = expected
        .iter()
        .map(|(name, state)| (name.to_string(), *state))
        .collect();
    assert_eq!(states(vc), expected);
}

fn committed(vc: &Vc, path: &Path) -> String {
    let file = vc.repository_file(path).unwrap();
    // 他のユーザーが読み取れず、本人も編集できない
    assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o400);
    fs::read_to_string(file).unwrap()
}

#[test]
fn git() {
    if !is_installed("git") {
        return;
    }
    let repo = Repository::new("git");
    repo.sh(
        "git init -q -b main . && git config user.name t && git config user.email t@example.com",
    );
    for name in [
        "same",
        "changed",
        "removed",
        "gone",
        "mode",
        "sub/あ b",
        "sub/c",
        "-dash",
        "both",
    ] {
        repo.write(name, "one\n");
    }
    repo.write(".gitignore", "*.o\n");
    repo.sh("git add -A && git commit -q -m first");
    repo.write("changed", "two\n");
    repo.write("sub/あ b", "two\n");
    repo.write("-dash", "two\n");
    repo.write("both", "two\n");
    repo.sh("git add both");
    repo.write("both", "three\n");
    repo.write("x.o", "");
    repo.write("unknown", "");
    repo.write("added", "");
    repo.sh("git add added; git rm -q removed; rm gone; chmod +x mode");

    let vc = repo.open("Git");
    expect(
        &vc,
        &[
            ("-dash", Modified),
            ("added", New),
            ("both", Modified),
            ("changed", Modified),
            ("gone", Removed),
            ("mode", Modified),
            ("removed", Removed),
            ("sub/あ b", Modified),
            ("unknown", Unversioned),
            ("x.o", Ignored),
        ],
    );
    let details = |name: &str| vc.entry(&repo.work().join(name)).details;
    assert_eq!(
        details("added"),
        "Mode changed from 000000 to 100644; Staged"
    );
    assert_eq!(details("both"), "Partially staged");
    assert_eq!(details("mode"), "Mode changed from 100644 to 100755");
    assert_eq!(committed(&vc, &repo.work().join("sub/あ b")), "one\n");
    assert_eq!(committed(&vc, &repo.work().join("unknown")), "");
    let files = vc.files_to_commit(&[repo.work().join("sub"), repo.work().join("changed")]);
    assert_eq!(files.unwrap(), ["changed", "sub/あ b"]);

    // 一部だけを更新した場合に、他のファイルの状態を維持する
    repo.write("changed", "one\n");
    repo.write("-dash", "one\n");
    vc.refresh(Some(&repo.work().join("changed"))).unwrap();
    assert_eq!(vc.entry(&repo.work().join("changed")).state, Normal);
    assert_eq!(vc.entry(&repo.work().join("-dash")).state, Modified);
    repo.write("-dash", "two\n");

    repo.run(&vc, Action::Add, &["unknown", "-dash"]);
    assert_eq!(
        details("unknown"),
        "Mode changed from 000000 to 100644; Staged"
    );
    repo.run(&vc, Action::Unstage, &["-dash"]);
    assert_eq!(details("-dash"), "");
    repo.run(&vc, Action::Revert, &["-dash", "removed", "gone", "mode"]);
    repo.run(
        &vc,
        Action::Commit("second\n\nbody"),
        &["both", "sub", "added", "unknown"],
    );
    expect(&vc, &[("x.o", Ignored)]);
    repo.run(&vc, Action::Remove, &["sub/あ b"]);
    expect(&vc, &[("sub/あ b", Removed), ("x.o", Ignored)]);

    // worktree では、.git がファイルになる
    repo.sh("git worktree add -q $R/tree");
    let candidates = vc::candidates(&repo.0.join("tree"));
    assert_eq!(candidates[0].vc.as_ref().unwrap().root, repo.0.join("tree"));
}

#[test]
fn git_conflict() {
    if !is_installed("git") {
        return;
    }
    let repo = Repository::new("git-conflict");
    repo.sh(
        "git init -q -b main . && git config user.name t && git config user.email t@example.com",
    );
    repo.write("dir/f.txt", "a\nb\nc\nd\ne\nf\ng\n");
    repo.sh("git add -A; git commit -q -m base; git checkout -q -b other");
    repo.write("dir/f.txt", "a\nremote\nc\nd\ne\nf\nG\n");
    repo.sh("git commit -q -a -m other; git checkout -q main");
    repo.write("dir/f.txt", "A\nlocal\nc\nd\ne\nf\ng\n");
    repo.sh("git commit -q -a -m main; git merge other");

    let vc = repo.open("Git");
    let path = repo.work().join("dir/f.txt");
    expect(&vc, &[("dir/f.txt", Conflict)]);
    let read = |side| {
        let version = vc.conflict_file(&path, side).unwrap().unwrap();
        assert!(version.is_temporary);
        fs::read_to_string(version.path).unwrap()
    };
    assert_eq!(read(Conflict::Local), "A\nlocal\nc\nd\ne\nf\ng\n");
    assert_eq!(read(Conflict::Remote), "a\nremote\nc\nd\ne\nf\nG\n");
    let base = "==== BASE ====\na\nb\n==== BASE ====\nc\nd\ne\nf\nG\n";
    assert_eq!(read(Conflict::Merged), base);
    assert!(
        vc.commit_message()
            .unwrap()
            .starts_with("Merge branch 'other'")
    );
    repo.write("dir/f.txt", "resolved\n");
    repo.run(&vc, Action::Resolve, &["dir/f.txt"]);
    expect(&vc, &[("dir/f.txt", Modified)]);

    // リモートに送信していないコミットの数
    repo.sh("git commit -q -m merged; git init -q --bare $R/up; git remote add origin $R/up");
    repo.sh("git push -q -u origin main");
    assert_eq!(vc.push_summary(), "");
    repo.sh("git commit -q --allow-empty -m x; git commit -q --allow-empty -m y");
    assert_eq!(vc.push_summary(), "2 unpushed commits");
    repo.run(&vc, Action::Push, &[]);
    assert_eq!(vc.push_summary(), "");
}

#[test]
fn mercurial() {
    if !is_installed("hg") {
        return;
    }
    let repo = Repository::new("hg");
    repo.sh("hg init .; printf '[ui]\\nusername = t\\n' > .hg/hgrc");
    for name in ["same", "changed", "removed", "gone", "sub/a b"] {
        repo.write(name, "one\n");
    }
    repo.write(".hgignore", "syntax: glob\n*.o\n");
    repo.sh("hg add; hg commit -m first");
    repo.write("changed", "two\n");
    repo.write("sub/a b", "two\n");
    repo.write("added", "");
    repo.write("unknown", "");
    repo.write("x.o", "");
    repo.sh("hg add added; hg rm removed; rm gone");
    let vc = repo.open("Mercurial");
    expect(
        &vc,
        &[
            ("added", New),
            ("changed", Modified),
            ("gone", Missing),
            ("removed", Removed),
            ("sub/a b", Modified),
            ("unknown", Unversioned),
            ("x.o", Ignored),
        ],
    );
    assert_eq!(committed(&vc, &repo.work().join("sub/a b")), "one\n");
    repo.run(&vc, Action::Revert, &["changed", "gone"]);
    repo.run(&vc, Action::Add, &["unknown"]);
    repo.run(
        &vc,
        Action::Commit("second"),
        &["added", "unknown", "sub", "removed"],
    );
    // hg revert は、変更前の内容を .orig に保存する
    expect(&vc, &[("changed.orig", Unversioned), ("x.o", Ignored)]);
}

#[test]
fn subversion() {
    if !is_installed("svn") {
        return;
    }
    let repo = Repository::new("svn");
    repo.sh("svnadmin create $R/repo; svn co -q file://$R/repo .");
    for name in [
        "same",
        "changed",
        "removed",
        "gone",
        "sub/a & b",
        "conflict",
    ] {
        repo.write(name, "one\n");
    }
    repo.sh("svn add -q --force .; svn ci -q -m first; svn co -q file://$R/repo $R/other");
    repo.sh("cd $R/other; echo other > conflict; svn ci -q -m other");
    repo.write("changed", "two\n");
    repo.write("sub/a & b", "two\n");
    repo.write("conflict", "mine\n");
    repo.write("added", "");
    repo.write("unknown", "");
    repo.sh("svn add -q added; svn rm -q removed; rm gone; svn up -q --accept postpone conflict");
    let vc = repo.open("Subversion");
    let mut found = states(&vc);
    // 競合時に作成されるファイル
    let extra: Vec<String> = found
        .keys()
        .filter(|name| name.starts_with("conflict."))
        .cloned()
        .collect();
    assert_eq!(extra.len(), 3);
    extra
        .iter()
        .for_each(|name| assert_eq!(found.remove(name), Some(Unversioned)));
    let expected = [
        ("added", New),
        ("changed", Modified),
        ("conflict", Conflict),
        ("gone", Missing),
        ("removed", Removed),
        ("sub/a & b", Modified),
        ("unknown", Unversioned),
    ];
    assert_eq!(
        found,
        expected
            .map(|(name, state)| (name.to_string(), state))
            .into()
    );
    let path = repo.work().join("conflict");
    let read =
        |side| fs::read_to_string(vc.conflict_file(&path, side).unwrap().unwrap().path).unwrap();
    assert_eq!(
        (read(Conflict::Local), read(Conflict::Remote)),
        ("mine\n".into(), "other\n".into())
    );
    assert_eq!(committed(&vc, &repo.work().join("sub/a & b")), "one\n");
    repo.run(&vc, Action::Resolve, &["conflict"]);
    repo.run(&vc, Action::Revert, &["changed", "gone"]);
    repo.run(&vc, Action::Add, &["unknown"]);
    repo.run(
        &vc,
        Action::Commit("second"),
        &["added", "unknown", "sub", "removed", "conflict"],
    );
    expect(&vc, &[]);
}

#[test]
fn bazaar() {
    if !is_installed("bzr") {
        return;
    }
    let repo = Repository::new("bzr");
    repo.sh("bzr init -q .; bzr whoami --branch 't <t@example.com>'");
    for name in ["same", "changed", "removed", "old", "mode", "sub/a b"] {
        repo.write(name, &format!("{name}\n"));
    }
    repo.sh("bzr add -q; bzr commit -q -m first");
    repo.write("changed", "two\n");
    repo.write("added", "");
    repo.write("unknown", "");
    repo.sh("bzr add -q added; bzr rm -q removed; bzr mv -q old new; chmod +x mode");
    let vc = repo.open("Bazaar");
    expect(
        &vc,
        &[
            ("added", New),
            ("changed", Modified),
            ("mode", Modified),
            ("new", Renamed),
            ("removed", Removed),
            ("unknown", Unversioned),
        ],
    );
    assert_eq!(vc.entry(&repo.work().join("new")).details, "old ➡ new");
    assert_eq!(committed(&vc, &repo.work().join("changed")), "changed\n");
    repo.run(&vc, Action::Revert, &["changed"]);
    repo.run(&vc, Action::Add, &["unknown"]);
    repo.run(&vc, Action::Commit("second"), &[]);
    expect(&vc, &[]);
}

#[test]
fn cvs() {
    if !is_installed("cvs") {
        return;
    }
    let repo = Repository::new("cvs");
    repo.sh(
        "cvs -d $R/repo init; mkdir $R/repo/m; cd $R; rmdir work; cvs -Q -d $R/repo co -d work m",
    );
    for name in ["same", "changed", "sub/a"] {
        repo.write(name, "one\n");
    }
    repo.sh("cvs -Q add same changed sub; cvs -Q add sub/a; cvs -Q commit -m first");
    // 更新日時の精度は1秒のため、異なる長さで上書きして変更を検出できるようにする
    std::thread::sleep(std::time::Duration::from_millis(1100));
    repo.write("changed", "changed\n");
    repo.write("added", "x\n");
    repo.write("new/deep", "x\n");
    repo.sh("cvs -Q add added");
    let vc = repo.open("CVS");
    let state = |name: &str| vc.entry(&repo.work().join(name)).state;
    assert_eq!((state("same"), state("sub/a")), (Normal, Normal));
    assert_eq!((state("changed"), state("added")), (Modified, New));
    assert_eq!(state("new/deep"), Unversioned);
    assert_eq!(committed(&vc, &repo.work().join("changed")), "one\n");
    repo.run(&vc, Action::Add, &["new/deep"]);
    assert_eq!(state("new/deep"), New);
    repo.run(
        &vc,
        Action::Commit("second"),
        &["changed", "added", "new/deep"],
    );
    expect(&vc, &[]);
}
