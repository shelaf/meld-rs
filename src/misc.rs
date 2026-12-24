// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/misc.py を Rust へ移植したもの

use std::path::Path;

use fancy_regex::Regex;
use gettextrs::gettext;

pub fn all_same<T: PartialEq>(items: &[T]) -> bool {
    items.windows(2).all(|pair| pair[0] == pair[1])
}

/// 共通部分を除いた短い名前を返す。ファイル名が同じ場合は区別できる親フォルダ名を添える
pub fn shorten_names(names: &[String]) -> Vec<String> {
    let Some((first, rest)) = names.split_first() else {
        return Vec::new();
    };
    let common = Path::new(first).ancestors().skip(1).find(|parent| {
        rest.iter()
            .all(|n| Path::new(n).ancestors().skip(1).any(|p| p == *parent))
    });
    let Some(common) = common else {
        return names.to_vec();
    };
    let basenames: Vec<String> = names
        .iter()
        .map(|path| {
            Path::new(path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    if !all_same(&basenames) {
        return basenames
            .into_iter()
            .map(|name| {
                if name.is_empty() {
                    gettext("[None]")
                } else {
                    name
                }
            })
            .collect();
    }
    names
        .iter()
        .zip(basenames)
        .map(|(path, name)| {
            let relative = Path::new(path)
                .strip_prefix(common)
                .unwrap_or(Path::new(path));
            let mut parts = relative.components();
            match (parts.next(), parts.next()) {
                (Some(part), Some(_)) => format!("[{}] {name}", part.as_os_str().to_string_lossy()),
                _ => name,
            }
        })
        .collect()
}

/// 重なり合う区間と隣接する区間を統合する
pub fn merge_intervals(mut intervals: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    intervals.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in intervals {
        match merged.last_mut() {
            Some(last) if last.1 >= start => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// フィルタが改行を除去し、行の対応が崩れることを示す
#[derive(Debug, PartialEq, Eq)]
pub struct NewlineRemoved;

/// 除去対象の区間をバイト位置で返す。グループを含む正規表現ではグループの範囲のみが対象になる
pub fn filter_ranges<'a>(
    text: &str,
    regexes: impl IntoIterator<Item = &'a Regex>,
) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for regex in regexes {
        let first = usize::from(regex.captures_len() > 1);
        // 後戻りの上限を超えた場合、以降の一致は適用しない
        for captures in regex.captures_iter(text).map_while(Result::ok) {
            let groups = (first..regex.captures_len()).filter_map(|i| captures.get(i));
            ranges.extend(
                groups
                    .map(|m| (m.start(), m.end()))
                    .filter(|(start, end)| start != end),
            );
        }
    }
    merge_intervals(ranges)
}

pub fn remove_ranges(text: &str, ranges: &[(usize, usize)]) -> Result<String, NewlineRemoved> {
    let mut result = String::with_capacity(text.len());
    let mut offset = 0;
    for &(start, end) in ranges {
        if text[start..end].contains('\n') {
            return Err(NewlineRemoved);
        }
        result += &text[offset..start];
        offset = end;
    }
    result += &text[offset..];
    Ok(result)
}

/// ペイン間でスクロール位置を揃える基準点を、表示領域内の割合で返す
///
/// 通常は中央とし、文書の先頭と末尾では行数の異なる文書同士でも端まで
/// 表示できるように、それぞれ 0.0 と 1.0 へ線形に近づける。
pub fn calc_syncpoint(value: f64, lower: f64, upper: f64, page_size: f64) -> f64 {
    let half = page_size / 2.0;
    if half == 0.0 {
        return 0.0;
    }
    let first = (value - lower) / half;
    let last = (value - (upper - 1.5 * page_size)) / half;
    0.5 * first.min(1.0) + 0.5 * last.max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 重なりの有無と入力順にかかわらず区間を統合する
    #[test]
    fn intervals() {
        for (input, expected) in [
            (vec![(1, 5), (5, 9), (10, 11), (0, 20)], vec![(0, 20)]),
            (
                vec![(1, 5), (6, 9), (10, 11)],
                vec![(1, 5), (6, 9), (10, 11)],
            ),
            (
                vec![(5, 9), (1, 5), (11, 20), (10, 12)],
                vec![(1, 9), (10, 20)],
            ),
            (vec![(1, 5), (7, 8), (1, 5)], vec![(1, 5), (7, 8)]),
            (vec![(1, 5), (4, 10), (9, 15)], vec![(1, 15)]),
        ] {
            assert_eq!(merge_intervals(input), expected);
        }
    }

    // 文書の先頭・中間・末尾での基準点
    #[test]
    fn syncpoint() {
        for (value, lower, expected) in [
            (0.0, 0.0, 0.0),
            (25.0, 0.0, 0.25),
            (50.0, 0.0, 0.5),
            (25.0, 25.0, 0.0),
            (50.0, 25.0, 0.25),
            (500.0, 0.0, 0.5),
            (850.0, 0.0, 0.5),
            (875.0, 0.0, 0.75),
            (900.0, 0.0, 1.0),
        ] {
            assert_eq!(calc_syncpoint(value, lower, 1000.0, 100.0), expected);
        }
    }

    // 共通部分の除去と、同名ファイルの区別
    #[test]
    fn names() {
        for (paths, expected) in [
            (vec!["/srv/foo1", "/srv/foo2"], vec!["foo1", "foo2"]),
            (vec!["/srv/bar/foo1", "/srv/woo/foo2"], vec!["foo1", "foo2"]),
            (
                vec!["/srv/bar/foo1", "/srv/woo/foo1"],
                vec!["[bar] foo1", "[woo] foo1"],
            ),
            (
                vec!["/srv/bar/deep/deep", "/srv/bar/shallow"],
                vec!["deep", "shallow"],
            ),
            (
                vec!["/srv/bar/deep/deep/foo1", "/srv/bar/shallow/foo1"],
                vec!["[deep] foo1", "[shallow] foo1"],
            ),
            (
                vec!["/srv/bar/subdir/subsub", "/srv/bar/"],
                vec!["subsub", "bar"],
            ),
            (vec!["nothing in", "common"], vec!["nothing in", "common"]),
            (
                vec!["<unnamed>", "/srv/real/path"],
                vec!["<unnamed>", "/srv/real/path"],
            ),
        ] {
            let paths: Vec<String> = paths.into_iter().map(String::from).collect();
            assert_eq!(shorten_names(&paths), expected);
        }
    }

    // グループの有無、重なり、複数行、不一致の場合のテキストフィルタ
    #[test]
    fn text_filters() {
        let regexes: Vec<Regex> = [
            "#.*",
            r"/\*.*\*/",
            "a(.*)b",
            "x(.*)y(.*)z",
            r"\$\w+:([^\n$]+)\$",
        ]
        .iter()
        .map(|p| Regex::new(&format!("(?m){p}")).unwrap())
        .collect();
        for (text, ranges, expected) in [
            ("# asdasdasdasdsad", vec![(0, 17)], ""),
            ("asdasdasdasdsab", vec![(1, 14)], "ab"),
            ("xasdyasdz", vec![(1, 4), (5, 8)], "xyz"),
            ("qaqxqbyqzq", vec![(2, 6), (7, 8)], "qayzq"),
            ("qaqxqybqzq", vec![(2, 8)], "qazq"),
            ("/*a*/ub", vec![(0, 6)], "b"),
            ("xasdyasdx", vec![], "xasdyasdx"),
            ("#ab\na2b", vec![(0, 3), (5, 6)], "\nab"),
            ("$Author: John Doe $", vec![(8, 18)], "$Author:$"),
        ] {
            assert_eq!(filter_ranges(text, &regexes), ranges, "{text}");
            assert_eq!(remove_ranges(text, &ranges).as_deref(), Ok(expected));
        }
    }

    // 改行を除去するフィルタは行の対応を崩すためエラーになる
    #[test]
    fn newline_removal() {
        assert_eq!(remove_ranges("a\nb", &[(0, 2)]), Err(NewlineRemoved));
    }
}
