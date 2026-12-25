// SPDX-License-Identifier: GPL-2.0-or-later
use std::env;
use std::path::PathBuf;

use gtk::{gio, glib};

/// 元の Meld と同じ ID では、起動中の Meld へ D-Bus 経由で処理が渡るため別の ID とする
pub const APPLICATION_ID: &str = "org.gnome.Meld.Rust";
pub const ICON_NAME: &str = "org.gnome.Meld";
pub const RESOURCE_BASE: &str = "/org/gnome/meld";
/// 履歴を保存するフォルダの名前
pub const USER_FOLDER: &str = "meld-rs";
const GETTEXT_DOMAIN: &str = "meld";

/// インストール先の share、なければビルド時の出力を返す
fn share_dir() -> PathBuf {
    let installed = env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.parent()?.join("share")))
        .filter(|share| share.join("meld/gschemas.compiled").exists());
    installed.unwrap_or_else(|| PathBuf::from(env!("MELD_BUILD_SHARE")))
}

pub fn data_dir() -> PathBuf {
    share_dir().join("meld")
}

/// 翻訳とリソースを登録する。GTK の初期化前に実行すること
pub fn init() -> Result<(), glib::Error> {
    use gettextrs::{
        LocaleCategory, bind_textdomain_codeset, bindtextdomain, setlocale, textdomain,
    };
    // SAFETY: 起動直後の、他のスレッドを生成する前に実行する
    unsafe { setlocale(LocaleCategory::LcAll, "") };
    // git difftool などから起動した場合に、別のリポジトリを操作することを防ぐ
    for name in ["GIT_DIR", "GIT_WORK_TREE"] {
        // SAFETY: 同上
        unsafe { env::remove_var(name) };
    }
    // 翻訳を読み込めない場合は英語で表示すればよく、起動は中止しない
    let _ = bindtextdomain(GETTEXT_DOMAIN, share_dir().join("locale"));
    let _ = bind_textdomain_codeset(GETTEXT_DOMAIN, "UTF-8");
    let _ = textdomain(GETTEXT_DOMAIN);

    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/meld.gresource"));
    gio::resources_register(&gio::Resource::from_data(&glib::Bytes::from_static(bytes))?);
    Ok(())
}
