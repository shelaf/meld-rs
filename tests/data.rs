// SPDX-License-Identifier: GPL-2.0-or-later
// ビルドで生成した、配布するファイルの書式を検証する。コマンドがインストールされていない場合は省略する

use std::io::ErrorKind;
use std::process::Command;

use meld::config;

fn validate(command: &str, args: &[&str], file: &str) {
    let path = config::data_dir().with_file_name(file);
    assert!(path.exists(), "{path:?}");
    match Command::new(command).args(args).arg(&path).output() {
        Err(e) if e.kind() == ErrorKind::NotFound => eprintln!("{command} がないため省略する"),
        output => {
            let output = output.unwrap();
            let message = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{message}");
        }
    }
}

#[test]
fn desktop_file() {
    let file = "applications/io.github.shelaf.MeldRs.desktop";
    validate("desktop-file-validate", &[], file);
}

#[test]
fn metainfo() {
    let file = "metainfo/io.github.shelaf.MeldRs.metainfo.xml";
    validate("appstreamcli", &["validate", "--no-net", "--explain"], file);
}
