# meld-rs

[Meld](https://meld.app/) 3.99.0(GTK 4 + libadwaita 版)を Rust で書き直したものです。ファイル、フォルダ、画像、バージョン管理された作業コピーを比較し、2つまたは3つのファイルをマージできます。

X11 と Wayland の両方に対応しています。同じ実行ファイルが起動時の環境に応じて切り替わり、`GDK_BACKEND=x11` または `GDK_BACKEND=wayland` で明示することもできます。

## ビルドと実行

必要なものは次のとおりです。

- Rust 1.92 以降
- GTK 4.20、GLib 2.86、GtkSourceView 5.18、libadwaita 1.8 以降
- gettext(`msgfmt`)、`glib-compile-resources`、`glib-compile-schemas`
- アーカイブを比較する場合は `bsdtar`(libarchive)

インストールせずに実行できます。

```sh
cargo run --release -- <ファイル|フォルダ> <ファイル|フォルダ>
```

`~/.local` にインストールする場合は次を実行します。引数で別の場所も指定できます。

```sh
./install.sh
```

Arch Linux では、コミット済みの内容からパッケージを作成できます。配置先が重なるため、公式の `meld` パッケージとは同時にインストールできません。

```sh
cd packaging/arch
makepkg -si
```

実行ファイルの名前は元の Meld と同じ `meld` です。アプリケーション ID は `org.gnome.Meld.Rust` なので、起動中の元の Meld とは別に動作します。設定(GSettings)と最近の比較は元の Meld と共有します。

## テスト

```sh
cargo test
```

`tests/gui.rs` は実際の画面を操作するため、X11 または Wayland の画面が必要です。`tests/vc.rs` は一時フォルダにリポジトリを作成し、インストールされていないバージョン管理のテストは省略します。

## 元の Meld との違い

- フォルダ比較では、すべてのペインのフォルダを選択するまで比較を開始しません。
- フォルダ比較では、一覧の取得とファイルの比較を複数のスレッドで並列に実行します。
- バージョン管理が対応していない操作(Subversion の push など)は無効になります。
- Bazaar の未管理ファイルを正しく表示し、CVS 1.11 系のリポジトリも開けます。
- ファイルの読み込み中は保存できません。途中までの内容による上書きを防ぐためです。
- アーカイブは gvfs でマウントせず、`bsdtar` で一時フォルダに読み取り専用で展開し、終了時に削除します。展開先は `TMPDIR` で変更できます。暗号化されたアーカイブには対応していません。
- 片側にしか存在しないファイルを開いた場合も、ペインを入れ替えられます。
- ヘルプは常に Web サイトの文書を開きます。
- Windows と macOS には対応していません。

## ライセンス

元の Meld と同じ GPL-2.0-or-later です(`COPYING`)。`src/vc/` は BSD-2-Clause です(`src/vc/LICENSE`)。著作権者は各ファイルの先頭に記載しています。
