#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-or-later
# 使い方: ./install.sh [インストール先]    既定のインストール先は ~/.local
# パッケージの作成時は、DESTDIR に仮の配置先を指定する
set -eu
cd "$(dirname "$0")"
prefix=${DESTDIR:-}${1:-$HOME/.local}
share=$prefix/share

out=$(cargo build --release --message-format=json-render-diagnostics |
    sed -n 's/.*"package_id":"[^"]*meld-rs[^"]*".*"out_dir":"\([^"]*\)".*/\1/p' | tail -n 1)
[ -d "$out/share/meld" ] || { echo "ビルドの出力が見つからない" >&2; exit 1; }

install -Dm755 target/release/meld "$prefix/bin/meld"
mkdir -p "$share"
cp -r "$out/share/." "$share/"
install -Dm644 data/meld.1 "$share/man/man1/meld.1"
install -Dm644 COPYING "$share/meld/COPYING"
for icon in scalable/apps/io.github.shelaf.MeldRs.svg symbolic/apps/io.github.shelaf.MeldRs-symbolic.svg; do
    install -Dm644 "data/icons/hicolor/$icon" "$share/icons/hicolor/$icon"
done

# キャッシュはパッケージに含めず、インストール時にパッケージマネージャーが更新する
[ -z "${DESTDIR:-}" ] || exit 0

for update in "gtk4-update-icon-cache -qtf $share/icons/hicolor" \
    "update-desktop-database -q $share/applications" "update-mime-database $share/mime"; do
    command -v "${update%% *}" >/dev/null && $update
done
echo "$prefix/bin/meld にインストールした"
