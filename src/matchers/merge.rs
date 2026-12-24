// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2009-2010 Piotr Piastucki <the_leech@users.berlios.de>
// Meld の meld/matchers/merge.py と diffutil.py のマージ処理を Rust へ移植したもの

use std::collections::VecDeque;

use super::differ::{Differ, MergedChunk, Texts};
use super::myers::{DiffChunk, Tag, opcodes};

type Pair = [Vec<DiffChunk>; 2];

/// 中央ペインとの2つの差分を、行範囲が重なるもの同士で統合する
pub(super) fn merge_diffs(
    left: &[DiffChunk],
    right: &[DiffChunk],
    texts: &Texts,
    auto_merge: bool,
) -> Vec<MergedChunk> {
    let mut seq: [VecDeque<DiffChunk>; 2] = [
        left.iter().copied().collect(),
        right.iter().copied().collect(),
    ];
    let mut merged = Vec::new();
    loop {
        let mut high = match (seq[0].front(), seq[1].front()) {
            (None, None) => return merged,
            (None, Some(_)) => 1,
            (Some(_), None) => 0,
            (Some(a), Some(b)) if a.start_a == b.start_a => {
                usize::from(a.tag != Tag::Insert && b.tag == Tag::Insert)
            }
            (Some(a), Some(b)) => usize::from(a.start_a > b.start_a),
        };
        let Some(first) = seq[high].pop_front() else {
            return merged;
        };
        let mut high_mark = first.end_a;
        let mut using: Pair = Default::default();
        using[high].push(first);

        while let Some(&other) = seq[1 - high].front() {
            let both_insert = first.tag == Tag::Insert && other.tag == Tag::Insert;
            if high_mark < other.start_a || (high_mark == other.start_a && !both_insert) {
                break;
            }
            seq[1 - high].pop_front();
            using[1 - high].push(other);
            if high_mark < other.end_a {
                high = 1 - high;
                high_mark = other.end_a;
            }
        }

        match (using[0].as_slice(), using[1].as_slice()) {
            ([], [chunk]) => merged.push((None, Some(*chunk))),
            ([chunk], []) => merged.push((Some(*chunk), None)),
            _ => combine(using, texts, auto_merge, &mut merged),
        }
    }
}

fn combine(using: Pair, texts: &Texts, auto_merge: bool, merged: &mut Vec<MergedChunk>) {
    let bounds = |chunks: &[DiffChunk]| (chunks[0], chunks[chunks.len() - 1]);
    let ((first0, last0), (first1, last1)) = (bounds(&using[0]), bounds(&using[1]));
    let l1 = first0.start_a.min(first1.start_a);
    let h1 = last0.end_a.max(last1.end_a);
    let low = |c: DiffChunk| (l1 + c.start_b).saturating_sub(c.start_a);
    let high = |c: DiffChunk| h1 + c.end_b - c.end_a;
    let (l0, h0) = (low(first0), high(last0));
    let (l2, h2) = (low(first1), high(last1));

    let mut push = |tag, a: (usize, usize), left: (usize, usize), right: (usize, usize)| {
        merged.push((
            Some(DiffChunk::new(tag, a.0, a.1, left.0, left.1)),
            Some(DiffChunk::new(tag, a.0, a.1, right.0, right.1)),
        ));
    };

    if h0 - l0 == h2 - l2 && texts[0].lines(l0..h0) == texts[2].lines(l2..h2) {
        let tag = match (l1 != h1, l0 == h0) {
            (true, true) => Tag::Delete,
            (true, false) => Tag::Replace,
            (false, _) => Tag::Insert,
        };
        return push(tag, (l1, h1), (l0, h0), (l2, h2));
    }
    if !auto_merge {
        return push(Tag::Conflict, (l1, h1), (l0, h0), (l2, h2));
    }

    let (len0, len1, len2) = (h0 - l0, h1 - l1, h2 - l2);
    if len0 > 0 && len2 > 0 && (len0 == len1 || len2 == len1 || len1 == 0) {
        for c in opcodes(&texts[0].lines(l0..h0), &texts[2].lines(l2..h2)) {
            let (start, end) = if len0 == len1 {
                (c.start_a, c.end_a)
            } else if len2 == len1 {
                (c.start_b, c.end_b)
            } else {
                (0, 0)
            };
            let tag = if c.tag == Tag::Equal {
                Tag::Replace
            } else {
                Tag::Conflict
            };
            push(
                tag,
                (l1 + start, l1 + end),
                (l0 + c.start_a, l0 + c.end_a),
                (l2 + c.start_b, l2 + c.end_b),
            );
        }
        return;
    }
    if using.iter().flatten().any(|c| c.tag != Tag::Delete) {
        return push(Tag::Conflict, (l1, h1), (l0, h0), (l2, h2));
    }

    // 双方が削除した範囲は削除として確定し、片方のみが削除した範囲だけを競合として残す
    let [mut left, mut right] = using.map(VecDeque::from);
    let (mut seq0, mut seq1): (Option<DiffChunk>, Option<DiffChunk>) = (None, None);
    let (mut i0, mut i1, mut end0, mut end1) = (0, 0, 0, 0);
    loop {
        if seq0.is_none() {
            let Some(chunk) = left.pop_front() else { break };
            (seq0, i0, end0) = (Some(chunk), chunk.start_a, chunk.end_b);
        }
        if seq1.is_none() {
            let Some(chunk) = right.pop_front() else {
                break;
            };
            (seq1, i1, end1) = (Some(chunk), chunk.start_a, chunk.end_b);
        }
        let (Some(a), Some(b)) = (seq0, seq1) else {
            break;
        };
        let start = i0.max(i1);
        if i0 != i1 {
            push(
                Tag::Conflict,
                (i0.min(i1), start),
                (a.start_b.saturating_sub(start - i1), a.start_b),
                (b.start_b.saturating_sub(start - i0), b.start_b),
            );
        }
        let end = a.end_a.min(b.end_a);
        if start != end {
            push(
                Tag::Delete,
                (start, end),
                (a.start_b, a.end_b),
                (b.start_b, b.end_b),
            );
        }
        (i0, i1) = (end, end);
        seq0 = seq0.filter(|c| c.end_a != end);
        seq1 = seq1.filter(|c| c.end_a != end);
    }
    if let Some(c) = seq0 {
        push(
            Tag::Conflict,
            (i0, c.end_a),
            (c.start_b, c.end_b),
            (end1, end1 + c.end_a - i0),
        );
    } else if let Some(c) = seq1 {
        push(
            Tag::Conflict,
            (i1, c.end_a),
            (end0, end0 + c.end_a - i1),
            (c.start_b, c.end_b),
        );
    }
}

fn copy_lines(texts: &Texts, pane: usize, start: usize, end: usize, merged: &mut Vec<String>) {
    if start < end {
        merged.extend(
            texts[pane]
                .lines(start..end)
                .iter()
                .map(|line| line.to_string()),
        );
    }
}

fn apply_change(texts: &Texts, pane: usize, change: DiffChunk, merged: &mut Vec<String>) {
    if matches!(change.tag, Tag::Insert | Tag::Replace) {
        copy_lines(texts, pane, change.start_b, change.end_b, merged);
    }
}

/// 左右の変更を中央へ統合する。mark_conflicts の指定時は競合行に (??) を付け、その行番号も返す
pub fn merge_3_files(differ: &Differ, texts: &Texts, mark_conflicts: bool) -> (String, Vec<usize>) {
    const CONFLICT_MARK: &str = "(??)";
    let mut merged = Vec::new();
    let mut unresolved = Vec::new();
    let mut last = 0;
    for &(left, right) in differ.all_changes() {
        let start = left
            .into_iter()
            .chain(right)
            .map(|c| c.start_a)
            .max()
            .unwrap_or(last);
        copy_lines(texts, 1, last, start, &mut merged);
        last = start;
        match (left, right) {
            (Some(a), Some(b)) if a.tag == Tag::Conflict => {
                if !mark_conflicts {
                    continue;
                }
                let end = a.end_a.max(b.end_a);
                if start >= end {
                    unresolved.push(merged.len());
                    merged.push(CONFLICT_MARK.to_string());
                }
                for line in texts[1].lines(start..end.max(start)) {
                    unresolved.push(merged.len());
                    merged.push(format!("{CONFLICT_MARK}{line}"));
                }
                last = end;
            }
            (Some(change), _) => {
                apply_change(texts, 0, change, &mut merged);
                last += change.end_a - change.start_a;
            }
            (None, Some(change)) => {
                apply_change(texts, 2, change, &mut merged);
                last += change.end_a - change.start_a;
            }
            (None, None) => {}
        }
    }
    copy_lines(texts, 1, last, texts[1].line_count(), &mut merged);
    (merged.join("\n"), unresolved)
}

/// 競合しない変更をすべて from から to へ取り込む
pub fn merge_2_files(differ: &Differ, texts: &Texts, from: usize, to: usize) -> String {
    let mut merged = Vec::new();
    let mut last = 0;
    for change in differ.pair_changes(to, from) {
        if change.tag == Tag::Conflict {
            copy_lines(texts, to, last, change.end_a, &mut merged);
        } else {
            copy_lines(texts, to, last, change.start_a, &mut merged);
            apply_change(texts, from, change, &mut merged);
        }
        last = change.end_a;
    }
    copy_lines(texts, to, last, texts[to].line_count(), &mut merged);
    merged.join("\n")
}
