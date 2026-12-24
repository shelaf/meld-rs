// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009, 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/matchers/diffutil.py を Rust へ移植したもの

use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use super::merge;
use super::myers::{DiffChunk, Tag, difference_opcodes};

/// 比較対象のテキストを行単位で参照する
pub trait LineSource {
    fn line_count(&self) -> usize;
    fn lines(&self, range: Range<usize>) -> Vec<Arc<str>>;
}

impl LineSource for Vec<Arc<str>> {
    fn line_count(&self) -> usize {
        self.len()
    }

    fn lines(&self, range: Range<usize>) -> Vec<Arc<str>> {
        self[range].to_vec()
    }
}

pub type Texts<'a> = [&'a dyn LineSource];

/// 中央ペインから見た (左, 右) への変更。2ペインの場合、右は常に None
pub type MergedChunk = (Option<DiffChunk>, Option<DiffChunk>);

/// 直前の比較結果との差。行内強調の再計算範囲を絞るために使用する
#[derive(Debug, Default)]
pub struct ChunkChanges {
    pub removed: Vec<MergedChunk>,
    pub added: Vec<MergedChunk>,
    pub modified: Option<MergedChunk>,
}

/// ある行に対応する、現在・前・次の変更の番号
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Location {
    pub current: Option<usize>,
    pub prev: Option<usize>,
    pub next: Option<usize>,
}

#[derive(Default)]
pub struct Differ {
    pub ignore_blanks: bool,
    pub auto_merge: bool,
    /// 自動マージで解決できなかった行
    pub unresolved: Vec<usize>,
    pub syncpoints: Syncpoints,
    pub conflicts: Vec<usize>,
    num_sequences: usize,
    seqlength: [usize; 3],
    diffs: [Vec<DiffChunk>; 2],
    merge_cache: Vec<MergedChunk>,
    old_merge_cache: HashSet<MergedChunk>,
    changed_chunks: Option<MergedChunk>,
    line_cache: [Vec<Location>; 3],
    mergeable: [bool; 4],
    initialised: bool,
}

fn chunk_order(chunk: &MergedChunk) -> usize {
    chunk.0.or(chunk.1).map_or(0, |c| c.start_a)
}

fn select(chunk: &MergedChunk, side: usize) -> Option<DiffChunk> {
    if side == 0 { chunk.0 } else { chunk.1 }
}

fn shift(value: usize, offset: isize) -> usize {
    value.saturating_add_signed(offset)
}

fn trim_blank_lines(chunk: DiffChunk, a: &dyn LineSource, b: &dyn LineSource) -> Option<DiffChunk> {
    let trim = |text: &dyn LineSource, start: usize, end: usize| {
        let lines = text.lines(start..end);
        let Some(first) = lines.iter().position(|line| !line.is_empty()) else {
            return (end, end);
        };
        let last = lines
            .iter()
            .rposition(|line| !line.is_empty())
            .unwrap_or(first);
        (start + first, start + last + 1)
    };
    let (start_a, end_a) = trim(a, chunk.start_a, chunk.end_a);
    let (start_b, end_b) = trim(b, chunk.start_b, chunk.end_b);
    let tag = match (start_a == end_a, start_b == end_b) {
        (true, true) => return None,
        (true, false) if chunk.tag == Tag::Replace => Tag::Insert,
        (false, true) if chunk.tag == Tag::Replace => Tag::Delete,
        _ => chunk.tag,
    };
    Some(DiffChunk::new(tag, start_a, end_a, start_b, end_b))
}

/// 中央ペインとの組ごとの (中央の行, 相手の行)
pub type Syncpoints = [Vec<(usize, usize)>; 2];

/// 中央ペインとの組ごとの差分。長い時間を要することがあるため、別スレッドでも計算できる
pub fn diff_all(texts: &[Vec<Arc<str>>], syncpoints: &Syncpoints) -> [Vec<DiffChunk>; 2] {
    let mut diffs: [Vec<DiffChunk>; 2] = Default::default();
    for (side, points) in syncpoints
        .iter()
        .enumerate()
        .take(texts.len().saturating_sub(1))
    {
        diffs[side] = difference_opcodes(&texts[1], &texts[side * 2], points);
    }
    diffs
}

impl Differ {
    pub fn set_sequences(&mut self, texts: &Texts) -> ChunkChanges {
        let lines: Vec<_> = texts
            .iter()
            .map(|text| text.lines(0..text.line_count()))
            .collect();
        self.set_diffs(diff_all(&lines, &self.syncpoints), texts)
    }

    /// diff_all の結果を反映する。texts は計算時と同じ内容であること
    pub fn set_diffs(&mut self, diffs: [Vec<DiffChunk>; 2], texts: &Texts) -> ChunkChanges {
        assert!(texts.len() <= 3);
        self.reset(texts.len());
        for (length, text) in self.seqlength.iter_mut().zip(texts) {
            *length = text.line_count();
        }
        self.diffs = diffs;
        self.initialised = true;
        self.update_merge_cache(texts)
    }

    pub fn clear(&mut self) -> ChunkChanges {
        self.reset(self.num_sequences);
        self.old_merge_cache.clear();
        self.update_merge_cache(&[])
    }

    fn reset(&mut self, num_sequences: usize) {
        self.num_sequences = num_sequences;
        self.seqlength = [0; 3];
        self.diffs = Default::default();
        self.initialised = false;
    }

    /// sequence の start 行目で行数が size_change だけ変化したことを反映する
    pub fn change_sequence(
        &mut self,
        sequence: usize,
        start: usize,
        size_change: isize,
        texts: &Texts,
    ) -> ChunkChanges {
        if sequence == 1 {
            self.update_unresolved(start, size_change);
        }
        if sequence != 2 {
            self.rediff(0, sequence, start, size_change, texts);
        }
        if sequence == 2 || (sequence == 1 && self.num_sequences == 3) {
            self.rediff(1, sequence, start, size_change, texts);
        }
        self.seqlength[sequence] = shift(self.seqlength[sequence], size_change);

        // 編集箇所以外に影響がないと仮定した場合の変更一覧を求め、実際の結果と比較する
        let move_after = |line: usize| {
            if line > start {
                shift(line, size_change)
            } else {
                line
            }
        };
        let mut touched = None;
        let mut expected = HashSet::new();
        for merged in &self.merge_cache {
            let mut sides = [merged.0, merged.1];
            let mut changed = false;
            for (side, slot) in sides.iter_mut().enumerate() {
                let Some(chunk) = slot else { continue };
                if sequence == 1 {
                    changed |= (chunk.start_a..chunk.end_a).contains(&start);
                    chunk.start_a = move_after(chunk.start_a);
                    chunk.end_a = move_after(chunk.end_a);
                } else if sequence == side * 2 {
                    changed |= (chunk.start_b..chunk.end_b).contains(&start);
                    chunk.start_b = move_after(chunk.start_b);
                    chunk.end_b = move_after(chunk.end_b);
                }
            }
            let merged = (sides[0], sides[1]);
            if changed {
                touched = Some(merged);
            }
            expected.insert(merged);
        }
        self.old_merge_cache = expected;
        self.changed_chunks = touched;
        self.update_merge_cache(texts)
    }

    fn update_unresolved(&mut self, start: usize, size_change: isize) {
        let removed_end = shift(start, -size_change.min(0));
        self.unresolved.retain_mut(|line| {
            if *line < start {
                return true;
            }
            if *line < removed_end || (size_change == 0 && *line == start) {
                return false;
            }
            *line = shift(*line, size_change);
            true
        });
    }

    fn rediff(
        &mut self,
        side: usize,
        sequence: usize,
        start: usize,
        size_change: isize,
        texts: &Texts,
    ) {
        let other = side * 2;
        let diffs = &mut self.diffs[side];
        let locate = |line: usize| {
            let end = |c: &DiffChunk| if sequence == 1 { c.end_a } else { c.end_b };
            diffs
                .iter()
                .position(|c| line < end(c))
                .unwrap_or(diffs.len())
        };
        let located = locate(start);
        let last = if size_change < 0 {
            locate(shift(start, -size_change))
        } else {
            located
        };

        // 前後の変更も含めて再比較し、隣接する変更との結合や分割を反映する
        let (first, low_a, low_b) = match located.checked_sub(1) {
            Some(first) => (first, diffs[first].start_a, diffs[first].start_b),
            None => (0, 0, 0),
        };
        let (last, high_a, high_b) = match diffs.get(last) {
            Some(chunk) => (last + 1, chunk.end_a, chunk.end_b),
            None => (last, self.seqlength[1], self.seqlength[other]),
        };
        let offset_a = if sequence == 1 { size_change } else { 0 };
        let offset_b = if sequence == other { size_change } else { 0 };

        let lines_a = texts[1].lines(low_a..shift(high_a, offset_a));
        let lines_b = texts[other].lines(low_b..shift(high_b, offset_b));
        for chunk in &mut diffs[last..] {
            chunk.start_a = shift(chunk.start_a, offset_a);
            chunk.end_a = shift(chunk.end_a, offset_a);
            chunk.start_b = shift(chunk.start_b, offset_b);
            chunk.end_b = shift(chunk.end_b, offset_b);
        }
        let updated = difference_opcodes(&lines_a, &lines_b, &[])
            .into_iter()
            .map(|c| {
                DiffChunk::new(
                    c.tag,
                    c.start_a + low_a,
                    c.end_a + low_a,
                    c.start_b + low_b,
                    c.end_b + low_b,
                )
            });
        diffs.splice(first..last, updated);
    }

    fn update_merge_cache(&mut self, texts: &Texts) -> ChunkChanges {
        self.merge_cache = if self.num_sequences == 3 {
            merge::merge_diffs(&self.diffs[0], &self.diffs[1], texts, self.auto_merge)
        } else {
            self.diffs[0]
                .iter()
                .map(|&chunk| (Some(chunk), None))
                .collect()
        };
        if self.ignore_blanks {
            self.merge_cache = std::mem::take(&mut self.merge_cache)
                .into_iter()
                .map(|(left, right)| {
                    (
                        left.and_then(|c| trim_blank_lines(c, texts[1], texts[0])),
                        right.and_then(|c| trim_blank_lines(c, texts[1], texts[2])),
                    )
                })
                .filter(|chunk| *chunk != (None, None))
                .collect();
        }

        let current: HashSet<MergedChunk> = self.merge_cache.iter().copied().collect();
        let mut removed: Vec<_> = self.old_merge_cache.difference(&current).copied().collect();
        let mut added: Vec<_> = current.difference(&self.old_merge_cache).copied().collect();
        removed.sort_by_key(chunk_order);
        added.sort_by_key(chunk_order);
        let modified = self.changed_chunks.filter(|chunk| !removed.contains(chunk));

        let is_conflict = |c: Option<DiffChunk>| c.is_some_and(|c| c.tag == Tag::Conflict);
        let is_mergeable = |c: Option<DiffChunk>| c.is_some_and(|c| c.tag != Tag::Conflict);
        self.mergeable = [
            false,
            self.merge_cache.iter().any(|c| is_mergeable(c.0)),
            self.merge_cache.iter().any(|c| is_mergeable(c.1)),
            false,
        ];
        self.conflicts = (0..self.merge_cache.len())
            .filter(|&i| is_conflict(self.merge_cache[i].0) || is_conflict(self.merge_cache[i].1))
            .collect();
        self.update_line_cache();
        ChunkChanges {
            removed,
            added,
            modified,
        }
    }

    fn update_line_cache(&mut self) {
        for pane in 0..3 {
            let ranges: Vec<(usize, usize, usize)> = self
                .merge_cache
                .iter()
                .enumerate()
                .filter_map(|(i, merged)| {
                    let (start, end) = match pane {
                        1 => merged.0.or(merged.1).map(|c| (c.start_a, c.end_a))?,
                        _ => select(merged, pane / 2).map(|c| (c.start_b, c.end_b))?,
                    };
                    // 挿入位置には行がないため、直後の行を変更に含める
                    Some((i, start, if start == end { end + 1 } else { end }))
                })
                .collect();

            // 最終行の次の行への問い合わせにも応答する。行がない場合も、画面には1行分の領域がある
            let limit = self.seqlength[pane].max(1) + 1;
            let mut cache = vec![Location::default(); limit];
            let mut filled = 0;
            let mut prev = None;
            for (n, &(i, start, end)) in ranges.iter().enumerate() {
                let (start, end) = (start.min(limit), end.min(limit));
                if filled < start {
                    cache[filled..start].fill(Location {
                        current: None,
                        prev,
                        next: Some(i),
                    });
                }
                let next = ranges.get(n + 1).map(|range| range.0);
                cache[start..end].fill(Location {
                    current: Some(i),
                    prev,
                    next,
                });
                prev = Some(i);
                filled = end;
            }
            cache[filled..].fill(Location {
                current: None,
                prev,
                next: None,
            });
            self.line_cache[pane] = cache;
        }
    }

    pub fn locate_chunk(&self, pane: usize, line: usize) -> Location {
        self.line_cache[pane].get(line).copied().unwrap_or_default()
    }

    pub fn has_chunk(&self, to_pane: usize, chunk: &DiffChunk) -> bool {
        self.locate_chunk(1, chunk.start_a)
            .current
            .is_some_and(|i| select(&self.merge_cache[i], to_pane / 2) == Some(*chunk))
    }

    /// from_pane を基準とした index 番目の変更。to_pane の指定時は両者間の変更に限る
    pub fn get_chunk(
        &self,
        index: usize,
        from_pane: usize,
        to_pane: Option<usize>,
    ) -> Option<DiffChunk> {
        let merged = self.merge_cache.get(index)?;
        match (from_pane, to_pane) {
            (1, None) => merged.0.or(merged.1),
            (1, Some(to_pane)) => select(merged, to_pane / 2),
            _ => {
                let side = usize::from(from_pane == 2 || to_pane == Some(2));
                select(merged, side).map(DiffChunk::reversed)
            }
        }
    }

    /// 各ペインにおける index 番目の変更の開始行
    pub fn chunk_starts(&self, index: usize) -> [Option<usize>; 3] {
        let (left, right) = self.merge_cache[index];
        [
            left.map(|c| c.start_b),
            left.map(|c| c.start_a),
            right.map(|c| c.start_b),
        ]
    }

    pub fn diff_count(&self) -> usize {
        self.merge_cache.len()
    }

    /// 指定ペインへ (左, 右) から取り込める変更の有無
    pub fn has_mergeable_changes(&self, pane: usize) -> (bool, bool) {
        (self.mergeable[pane], self.mergeable[pane + 1])
    }

    pub fn all_changes(&self) -> &[MergedChunk] {
        &self.merge_cache
    }

    fn index_range(&self, pane: usize, lines: Range<usize>) -> (Option<usize>, Option<usize>) {
        let top = self.locate_chunk(pane, lines.start);
        let bottom = self.locate_chunk(pane, lines.end);
        (top.current.or(top.next), bottom.current.or(bottom.prev))
    }

    fn cached(&self, start: usize, end: usize) -> &[MergedChunk] {
        self.merge_cache
            .get(start..(end + 1).min(self.merge_cache.len()))
            .unwrap_or_default()
    }

    fn between(chunks: &[MergedChunk], from: usize, to: usize) -> Vec<DiffChunk> {
        if from == 1 {
            return chunks.iter().filter_map(|c| select(c, to / 2)).collect();
        }
        chunks
            .iter()
            .filter_map(|c| select(c, from / 2))
            .map(DiffChunk::reversed)
            .collect()
    }

    /// 隣接する2ペイン間のすべての変更
    pub fn pair_changes(&self, from: usize, to: usize) -> Vec<DiffChunk> {
        Self::between(&self.merge_cache, from, to)
    }

    /// 隣接する2ペイン間の変更のうち、いずれかの表示行範囲に含まれるもの
    pub fn pair_changes_in(
        &self,
        from: usize,
        to: usize,
        from_lines: Range<usize>,
        to_lines: Range<usize>,
    ) -> Vec<DiffChunk> {
        let (start1, end1) = self.index_range(from, from_lines);
        let (start2, end2) = self.index_range(to, to_lines);
        let missing = |start: Option<usize>, end: Option<usize>| start.is_none() || end.is_none();
        if missing(start1, end1) && missing(start2, end2) {
            return Vec::new();
        }
        let start = start1.into_iter().chain(start2).min();
        let end = end1.into_iter().chain(end2).max();
        match (start, end) {
            (Some(start), Some(end)) => Self::between(self.cached(start, end), from, to),
            _ => Vec::new(),
        }
    }

    fn single(chunks: &[MergedChunk], pane: usize) -> Vec<DiffChunk> {
        if pane == 1 {
            return chunks.iter().filter_map(|c| c.0.or(c.1)).collect();
        }
        Self::between(chunks, pane, 1)
    }

    pub fn single_changes(&self, pane: usize) -> Vec<DiffChunk> {
        Self::single(&self.merge_cache, pane)
    }

    pub fn single_changes_in(&self, pane: usize, lines: Range<usize>) -> Vec<DiffChunk> {
        match self.index_range(pane, lines) {
            (Some(start), Some(end)) => Self::single(self.cached(start, end), pane),
            _ => Vec::new(),
        }
    }

    pub fn sequences_identical(&self) -> bool {
        self.initialised && self.diffs.iter().all(Vec::is_empty)
    }
}
