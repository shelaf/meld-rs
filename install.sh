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
install -Dm644 data/mime/org.gnome.Meld.xml.in "$share/mime/packages/$id.xml"
mkdir -p "$share/applications" "$share/metainfo"
sed -e 's/@icon@/org.gnome.Meld/' -e "/^StartupNotify/a StartupWMClass=$id" \
    data/org.gnome.Meld.desktop.in.in >"$out/$id.desktop.in"
msgfmt --desktop --template="$out/$id.desktop.in" -d po -o "$share/applications/$id.desktop"

# 移植で生じた不具合が元の Meld へ報告されないように、報告先とソースの場所を変更する
sed -e "s/@appid@/$id/" -e 's|https://gitlab.gnome.org/GNOME/meld|https://github.com/shelaf/meld-rs|' \
    data/resources/data/org.gnome.Meld.metainfo.xml.in.in >"$out/$id.metainfo.xml.in"
# 翻訳の適用に必要な metainfo の定義は、gettext の版により含まれない
msgfmt --xml --template="$out/$id.metainfo.xml.in" -d po -o "$share/metainfo/$id.metainfo.xml" ||
    install -Dm644 "$out/$id.metainfo.xml.in" "$share/metainfo/$id.metainfo.xml"

# キャッシュはパッケージに含めず、インストール時にパッケージマネージャーが更新する
[ -z "${DESTDIR:-}" ] || exit 0

for update in "gtk4-update-icon-cache -qtf $share/icons/hicolor" \
    "update-desktop-database -q $share/applications" "update-mime-database $share/mime"; do
    command -v "${update%% *}" >/dev/null && $update
done
echo "$prefix/bin/meld にインストールした"
