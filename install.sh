#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# 使い方: ./install.sh [インストール先]    既定のインストール先は ~/.local
# パッケージの作成時は、DESTDIR に仮の配置先を指定する
set -eu
cd "$(dirname "$0")"
prefix=${DESTDIR:-}${1:-$HOME/.local}
share=$prefix/share
# Wayland ではアプリケーション ID、X11 では WM_CLASS により、ウィンドウと対応付けられる
id=org.gnome.Meld.Rust

out=$(cargo build --release --message-format=json-render-diagnostics |
    sed -n 's/.*"package_id":"[^"]*meld-rs[^"]*".*"out_dir":"\([^"]*\)".*/\1/p' | tail -n 1)
[ -d "$out/share/meld" ] || { echo "ビルドの出力が見つからない" >&2; exit 1; }

install -Dm755 target/release/meld "$prefix/bin/meld"
mkdir -p "$share"
cp -r "$out/share/." "$share/"
install -Dm644 data/meld.1 "$share/man/man1/meld.1"
for icon in scalable/apps/org.gnome.Meld.svg symbolic/apps/org.gnome.Meld-symbolic.svg; do
    install -Dm644 "data/icons/hicolor/$icon" "$share/icons/hicolor/$icon"
done
mkdir -p "$share/applications" "$share/metainfo" "$share/mime/packages"
msgfmt --desktop --template=data/org.gnome.Meld.desktop.in -d po -o "$share/applications/$id.desktop"

GETTEXTDATADIRS=gettext msgfmt --xml --template=data/mime/org.gnome.Meld.xml.in -d po \
    -o "$share/mime/packages/$id.xml"
# 翻訳の適用に必要な metainfo の定義は、gettext の版により含まれない
metainfo=data/resources/data/org.gnome.Meld.metainfo.xml.in
msgfmt --xml --template=$metainfo -d po -o "$share/metainfo/$id.metainfo.xml" ||
    install -Dm644 $metainfo "$share/metainfo/$id.metainfo.xml"

# キャッシュはパッケージに含めず、インストール時にパッケージマネージャーが更新する
[ -z "${DESTDIR:-}" ] || exit 0

for update in "gtk4-update-icon-cache -qtf $share/icons/hicolor" \
    "update-desktop-database -q $share/applications" "update-mime-database $share/mime"; do
    command -v "${update%% *}" >/dev/null && $update
done
echo "$prefix/bin/meld にインストールした"
