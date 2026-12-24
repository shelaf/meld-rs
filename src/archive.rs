// SPDX-License-Identifier: GPL-2.0-or-later
// Meld の meld/archivehelpers.py を、gvfs ではなく bsdtar を使用する形で Rust へ移植したもの

use std::cell::RefCell;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use gtk::{gio, glib, prelude::*};

/// アーカイブとして展開を試みる形式
const CONTENT_TYPES: [&str; 26] = [
    "application/java-archive",
    "application/vnd.android.package-archive",
    "application/vnd.ms-cab-compressed",
    "application/x-7z-compressed",
    "application/x-archive",
    "application/x-bzip-compressed-tar",
    "application/x-cd-image",
    "application/x-compressed-tar",
    "application/x-cpio",
    "application/x-deb",
    "application/x-iso9660-image",
    "application/x-lha",
    "application/x-lzh-compressed",
    "application/x-lzma-compressed-tar",
    "application/x-rar",
    "application/x-rar-compressed",
    "application/x-rpm",
    "application/x-stuffit",
    "application/x-tar",
    "application/x-tarz",
    "application/x-xar",
    "application/x-xz-compressed-tar",
    "application/x-zip",
    "application/x-zip-compressed",
    "application/zip",
    "application/x-zstd-compressed-tar",
];

/// 展開したアーカイブ
struct Extracted {
    name: String,
    /// アプリケーションの終了時に削除する一時フォルダ
    folder: PathBuf,
}

thread_local! {
    static EXTRACTED: RefCell<Vec<Extracted>> = const { RefCell::new(Vec::new()) };
}

pub fn is_archive(file: &gio::File) -> bool {
    let attributes = "standard::type,standard::content-type";
    let Ok(info) = file.query_info(
        attributes,
        gio::FileQueryInfoFlags::NONE,
        gio::Cancellable::NONE,
    ) else {
        return false;
    };
    info.file_type() == gio::FileType::Regular
        && info
            .content_type()
            .is_some_and(|t| CONTENT_TYPES.contains(&t.as_str()))
}

/// アーカイブを一時フォルダに展開し、そのフォルダを返す
///
/// gvfs の archive:// は、多くの環境で無効になったため使用しない。
pub async fn extract(file: &gio::File) -> Result<gio::File, String> {
    let path = file.path().ok_or("the archive is not a local file")?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = name.into_owned();
    let folder = glib::mkdtemp(glib::tmp_dir().join("meld-archive-XXXXXX"));
    let folder = folder.ok_or_else(|| io::Error::last_os_error().to_string())?;
    // 展開に失敗した場合も削除の対象とする
    EXTRACTED.with_borrow_mut(|extracted| {
        extracted.push(Extracted {
            name,
            folder: folder.clone(),
        });
    });
    let root = gio::File::for_path(&folder);
    let result = gio::spawn_blocking(move || run_bsdtar(&path, &folder)).await;
    result
        .unwrap_or_else(|_| Err("bsdtar".into()))
        .map(|()| root)
}

fn run_bsdtar(archive: &Path, folder: &Path) -> Result<(), String> {
    let output = Command::new("bsdtar")
        // 暗号化されている場合に、端末での入力を待たずに失敗させる
        .args(["-x", "--passphrase", "-", "-f"])
        .arg(archive)
        .arg("-C")
        .arg(folder)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("bsdtar: {e}"))?;
    // 一部だけを展開した場合に比較すると、欠けたファイルが差異として表示される
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().into());
    }
    // 保存した内容が終了時に失われることを防ぐため、編集できないようにする
    set_writable(folder, false).map_err(|e| e.to_string())
}

fn set_writable(path: &Path, writable: bool) -> io::Result<()> {
    let metadata = path.symlink_metadata()?;
    // リンク先は、展開したファイルとは限らない
    if metadata.is_symlink() {
        return Ok(());
    }
    let is_dir = metadata.is_dir();
    let mode = metadata.mode() & 0o555 | if is_dir { 0o500 } else { 0o400 };
    let mode = if writable { mode | 0o200 } else { mode };
    // 読み取れないフォルダの内容を処理できるように、先に変更する
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    if is_dir {
        for entry in fs::read_dir(path)? {
            set_writable(&entry?.path(), writable)?;
        }
    }
    Ok(())
}

/// ファイルが展開したアーカイブ内にある場合、アーカイブ名とその中のパスを返す
pub fn location_in_archive(file: &gio::File) -> Option<(String, Option<PathBuf>)> {
    let path = file.path()?;
    EXTRACTED.with_borrow(|extracted| {
        extracted.iter().find_map(|archive| {
            let relative = path.strip_prefix(&archive.folder).ok()?;
            let is_root = relative.as_os_str().is_empty();
            Some((archive.name.clone(), (!is_root).then(|| relative.into())))
        })
    })
}

pub fn remove_extracted() {
    for archive in EXTRACTED.take() {
        let folder = &archive.folder;
        if let Err(e) = set_writable(folder, true).and_then(|()| fs::remove_dir_all(folder)) {
            glib::g_warning!("meld", "{}: {e}", folder.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extraction() {
        if Command::new("bsdtar").arg("--version").output().is_err() {
            eprintln!("bsdtar がインストールされていないため省略する");
            return;
        }
        let base = glib::mkdtemp(glib::tmp_dir().join("meld-test-XXXXXX")).unwrap();
        let (source, target) = (base.join("in"), base.join("out"));
        fs::create_dir_all(source.join("sub")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(source.join("sub/f"), "text").unwrap();
        // 外部を指すリンクの権限は変更しない
        let outside = base.join("outside");
        fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("link")).unwrap();
        let archive = base.join("a.zip");
        let create = |extra: &[&str]| {
            let mut command = Command::new("bsdtar");
            command
                .args(["-c", "--format", "zip"])
                .args(extra)
                .arg("-f")
                .arg(&archive);
            let output = command.arg("-C").arg(&source).arg(".").output().unwrap();
            assert!(output.status.success(), "{output:?}");
        };

        create(&[]);
        run_bsdtar(&archive, &target).unwrap();
        assert_eq!(fs::read(target.join("sub/f")).unwrap(), b"text");
        let mode = |path: &Path| path.metadata().unwrap().mode() & 0o222;
        assert_eq!(
            (mode(&target.join("sub/f")), mode(&target.join("sub"))),
            (0, 0)
        );
        assert_ne!(mode(&outside), 0);

        // 暗号化されたものと破損したものは、入力を待たずにエラーとする
        set_writable(&target, true).unwrap();
        create(&[
            "--options",
            "zip:encryption=aes256",
            "--passphrase",
            "secret",
        ]);
        assert!(
            run_bsdtar(&archive, &target)
                .unwrap_err()
                .contains("passphrase")
        );
        fs::write(&archive, b"\x1f\x8b\x08").unwrap();
        assert!(!run_bsdtar(&archive, &target).unwrap_err().is_empty());
        set_writable(&target, true).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }
}
