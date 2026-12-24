// SPDX-License-Identifier: GPL-2.0-or-later
use std::path::{Path, PathBuf};
use std::process::Command;
use std::{env, fs};

fn run(command: &mut Command) {
    let status = command
        .status()
        .unwrap_or_else(|e| panic!("{command:?} を起動できない: {e}"));
    assert!(status.success(), "{command:?} が失敗した");
}

fn main() {
    println!("cargo::rerun-if-changed=data");
    println!("cargo::rerun-if-changed=po");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR は cargo が設定する"));
    let share = out.join("share");
    println!("cargo::rustc-env=MELD_BUILD_SHARE={}", share.display());

    let styles = share.join("meld/styles");
    fs::create_dir_all(&styles).unwrap();
    run(Command::new("glib-compile-schemas")
        .arg("--strict")
        .arg("--targetdir")
        .arg(share.join("meld"))
        .arg("data"));
    for name in ["meld-base", "meld-dark"] {
        let file = format!("{name}.style-scheme.xml");
        fs::copy(format!("data/styles/{file}.in"), styles.join(&file)).unwrap();
    }

    // msgfmt 用の ITS 定義は環境に依存するため、metainfo は未翻訳のまま埋め込む
    let metainfo = "data/org.gnome.Meld.metainfo.xml";
    let template = fs::read_to_string(format!("data/resources/{metainfo}.in.in")).unwrap();
    fs::create_dir_all(out.join("data")).unwrap();
    fs::write(
        out.join(metainfo),
        template.replace("@appid@", "org.gnome.Meld"),
    )
    .unwrap();
    run(Command::new("glib-compile-resources")
        .arg(format!("--sourcedir={}", out.display()))
        .arg("--sourcedir=data/resources")
        .arg("--sourcedir=data/icons/hicolor")
        .arg(format!("--target={}", out.join("meld.gresource").display()))
        .arg("data/resources/meld.gresource.xml"));

    let linguas = fs::read_to_string("po/LINGUAS").unwrap();
    for lang in linguas
        .lines()
        .filter(|line| !line.starts_with('#'))
        .flat_map(str::split_whitespace)
    {
        compile_messages(lang, &share.join("locale").join(lang).join("LC_MESSAGES"));
    }
}

fn compile_messages(lang: &str, dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    run(Command::new("msgfmt")
        .arg(format!("po/{lang}.po"))
        .arg("-o")
        .arg(dir.join("meld.mo")));
}
