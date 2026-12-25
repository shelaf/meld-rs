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
    println!("cargo::rerun-if-changed=gettext");
    println!("cargo::rerun-if-changed=po");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR は cargo が設定する"));
    let share = out.join("share");
    // 名前を変更したファイルが以前のビルドから残り、一緒に配布されることを防ぐ
    if share.exists() {
        fs::remove_dir_all(&share).unwrap();
    }
    println!("cargo::rustc-env=MELD_BUILD_SHARE={}", share.display());

    let styles = share.join("meld/styles");
    fs::create_dir_all(&styles).unwrap();
    run(Command::new("glib-compile-schemas")
        .arg("--strict")
        .arg("--targetdir")
        .arg(share.join("meld"))
        .arg("data"));
    // GtkSourceView は言語を区別せず最後の説明文を使用するため、翻訳を追加しない
    for name in ["meld-base", "meld-dark"] {
        let file = format!("{name}.style-scheme.xml");
        fs::copy(format!("data/styles/{file}.in"), styles.join(&file)).unwrap();
    }

    for dir in ["applications", "metainfo", "mime/packages"] {
        fs::create_dir_all(share.join(dir)).unwrap();
    }
    let translate = |format: &str, template: &str, output: &str| {
        Command::new("msgfmt")
            .env("GETTEXTDATADIRS", "gettext")
            .args([format, "--template", template, "-d", "po", "-o"])
            .arg(share.join(output))
            .status()
            .is_ok_and(|status| status.success())
    };
    // Wayland ではアプリケーション ID、X11 では WM_CLASS により、ウィンドウと対応付けられる
    let desktop = "applications/io.github.shelaf.MeldRs.desktop";
    assert!(translate(
        "--desktop",
        "data/io.github.shelaf.MeldRs.desktop.in",
        desktop
    ));
    let mime = "mime/packages/io.github.shelaf.MeldRs.xml";
    assert!(translate(
        "--xml",
        "data/mime/io.github.shelaf.MeldRs.xml.in",
        mime
    ));
    // 翻訳の適用に必要な metainfo の定義は、gettext の版により含まれない
    let template = "data/resources/data/io.github.shelaf.MeldRs.metainfo.xml.in";
    let metainfo = "metainfo/io.github.shelaf.MeldRs.metainfo.xml";
    if !translate("--xml", template, metainfo) {
        fs::copy(template, share.join(metainfo)).unwrap();
    }

    // msgfmt 用の ITS 定義は環境に依存するため、metainfo は未翻訳のまま埋め込む
    run(Command::new("glib-compile-resources")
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
