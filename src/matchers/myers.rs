// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2009-2013 Piotr Piastucki <the_leech@users.berlios.de>
// Copyright (C) 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/matchers/myers.py を Rust へ移植したもの

use std::collections::HashSet;
use std::hash::Hash;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tag {
    Replace,
    Delete,
    Insert,
    Conflict,
    Equal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DiffChunk {
    pub tag: Tag,
    pub start_a: usize,
    pub end_a: usize,
    pub start_b: usize,
    pub end_b: usize,
}

impl DiffChunk {
    pub fn new(tag: Tag, start_a: usize, end_a: usize, start_b: usize, end_b: usize) -> Self {
        Self {
            tag,
            start_a,
            end_a,
            start_b,
            end_b,
        }
    }

    pub fn reversed(self) -> Self {
        let tag = match self.tag {
            Tag::Insert => Tag::Delete,
            Tag::Delete => Tag::Insert,
            tag => tag,
        };
        Self::new(tag, self.start_b, self.end_b, self.start_a, self.end_a)
    }
}

/// (a の開始, b の開始, 長さ)
pub type Block = (usize, usize, usize);

/// 一致しない要素がこの数を超えた場合のみ、間引いた列で比較する
const DISCARD_THRESHOLD: usize = 10;
const KMER: usize = 3;

type Indexed<T> = (Vec<T>, Vec<usize>);

fn index_lines<T: Eq + Hash + Clone>(other: &[T], items: &[T]) -> Indexed<T> {
    let known: HashSet<&T> = other.iter().collect();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| known.contains(item))
        .map(|(i, item)| (item.clone(), i))
        .unzip()
}

fn index_kmers<T: Eq + Hash + Clone>(other: &[T], items: &[T]) -> Indexed<T> {
    let known: HashSet<&[T]> = other.windows(KMER).collect();
    let mut index = Vec::new();
    let mut next = 0;
    for (i, kmer) in items.windows(KMER).enumerate() {
        if !known.contains(kmer) {
            continue;
        }
        // 重なり合う kmer の要素を二重に記録しない
        index.extend(next.max(i)..i + KMER);
        next = i + KMER;
    }
    (index.iter().map(|&i| items[i].clone()).collect(), index)
}

struct Snake {
    parent: Option<usize>,
    x: usize,
    y: usize,
    len: usize,
}

/// Wu, Manber, Myers, Miller "An O(NP) Sequence Comparison Algorithm" (1989)
fn find_snakes<T: Eq>(a: &[T], b: &[T]) -> Vec<Block> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let (m, n) = (a.len(), b.len());
    let middle = m + 1;
    let delta = n + 1;
    let (dmin, dmax) = (middle.min(delta), middle.max(delta));
    let mut nodes: Vec<Snake> = Vec::new();
    let mut fp: Vec<(isize, Option<usize>)> = vec![(-1, None); n + m + 2];

    let mut slide = |k: usize, y: isize, node: Option<usize>| {
        let mut y = y as usize;
        let mut x = y + middle - k;
        let start = x;
        while x < m && y < n && a[x] == b[y] {
            x += 1;
            y += 1;
        }
        let len = x - start;
        if len == 0 {
            return (y as isize, node);
        }
        nodes.push(Snake {
            parent: node,
            x: start,
            y: y - len,
            len,
        });
        (y as isize, Some(nodes.len() - 1))
    };

    let mut last = None;
    for p in 0.. {
        let (mut yv, mut node) = (-1, None);
        for k in dmin - p..delta {
            let below = fp[k + 1];
            if yv < below.0 {
                (yv, node) = below;
            } else {
                yv += 1;
            }
            (yv, node) = slide(k, yv, node);
            fp[k] = (yv, node);
        }
        let (mut yh, mut node) = (-1, None);
        for k in (delta + 1..=dmax + p).rev() {
            let above = fp[k - 1];
            if yh <= above.0 {
                (yh, node) = above;
                yh += 1;
            }
            (yh, node) = slide(k, yh, node);
            fp[k] = (yh, node);
        }
        let (y, node) = if yv < yh {
            fp[delta + 1]
        } else {
            (fp[delta - 1].0 + 1, fp[delta - 1].1)
        };
        fp[delta] = slide(delta, y, node);
        if fp[delta].0 >= n as isize {
            last = fp[delta].1;
            break;
        }
    }

    let mut blocks = Vec::new();
    while let Some(i) = last {
        let snake = &nodes[i];
        blocks.push((snake.x, snake.y, snake.len));
        last = snake.parent;
    }
    blocks.reverse();
    blocks
}

/// 間引いた列での一致区間を、元の列の位置へ戻す
fn restore_blocks(blocks: Vec<Block>, aindex: &[usize], bindex: &[usize]) -> Vec<Block> {
    let mut restored: Vec<Block> = Vec::new();
    for (x, y, len) in blocks {
        let first = restored.len();
        for i in 0..len {
            let (x, y) = (aindex[x + i], bindex[y + i]);
            match restored[first..].last_mut() {
                Some(last) if last.0 + last.2 == x && last.1 + last.2 == y => last.2 += 1,
                _ => restored.push((x, y, 1)),
            }
        }
    }
    restored
}

/// 貪欲法で細切れになった一致区間を後方から結合し、差分を読みやすくする
fn join_blocks<T: Eq>(blocks: &[Block], a: &[T], b: &[T]) -> Vec<Block> {
    let Some((&terminator, mut rest)) = blocks.split_last() else {
        return Vec::new();
    };
    let mut joined = vec![terminator];
    while let Some((&(mut cur_a, mut cur_b, mut cur_len), mut before)) = rest.split_last() {
        while let Some((&(prev_a, prev_b, len), earlier)) = before.split_last() {
            let adjacent = prev_a + len == cur_a || prev_b + len == cur_b;
            if !adjacent || a[cur_a - len..cur_a] != b[cur_b - len..cur_b] {
                break;
            }
            cur_a -= len;
            cur_b -= len;
            cur_len += len;
            before = earlier;
        }
        joined.push((cur_a, cur_b, cur_len));
        rest = before;
    }
    joined.reverse();
    joined
}

fn match_with<T: Eq + Hash + Clone>(
    a: &[T],
    b: &[T],
    index: impl Fn(&[T], &[T]) -> Option<(Indexed<T>, Indexed<T>)>,
) -> Vec<Block> {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (mid_a, mid_b) = (&a[prefix..], &b[prefix..]);
    let suffix = mid_a
        .iter()
        .rev()
        .zip(mid_b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (mid_a, mid_b) = (
        &mid_a[..mid_a.len() - suffix],
        &mid_b[..mid_b.len() - suffix],
    );

    let worthwhile = index(mid_a, mid_b).filter(|((ia, _), (ib, _))| {
        mid_b.len() - ib.len() > DISCARD_THRESHOLD || mid_a.len() - ia.len() > DISCARD_THRESHOLD
    });
    let inner = match worthwhile {
        Some(((ia, aindex), (ib, bindex))) => {
            restore_blocks(find_snakes(&ia, &ib), &aindex, &bindex)
        }
        None => find_snakes(mid_a, mid_b),
    };

    let mut blocks = Vec::with_capacity(inner.len() + 3);
    if prefix > 0 {
        blocks.push((0, 0, prefix));
    }
    blocks.extend(
        inner
            .into_iter()
            .map(|(x, y, len)| (x + prefix, y + prefix, len)),
    );
    if suffix > 0 {
        blocks.push((a.len() - suffix, b.len() - suffix, suffix));
    }
    blocks.push((a.len(), b.len(), 0));
    join_blocks(&blocks, a, b)
}

/// 行単位の比較。末尾に長さ 0 の終端を含む
pub fn matching_blocks<T: Eq + Hash + Clone>(a: &[T], b: &[T]) -> Vec<Block> {
    match_with(a, b, |a, b| Some((index_lines(b, a), index_lines(a, b))))
}

/// 行内の文字単位の比較。末尾に長さ 0 の終端を含む
pub fn inline_matching_blocks(a: &[char], b: &[char]) -> Vec<Block> {
    match_with(a, b, |a, b| {
        (a.len() >= KMER || b.len() >= KMER).then(|| (index_kmers(b, a), index_kmers(a, b)))
    })
}

fn segments<T: Eq + Hash + Clone>(
    a: &[T],
    b: &[T],
    syncpoints: &[(usize, usize)],
) -> Vec<Vec<Block>> {
    let mut bounds = syncpoints.to_vec();
    let last = bounds.last().copied().unwrap_or((0, 0));
    if bounds.is_empty() || last.0 < a.len() || last.1 < b.len() {
        bounds.push((a.len(), b.len()));
    }
    let (mut ai, mut bi) = (0, 0);
    let mut result = Vec::new();
    for (aj, bj) in bounds {
        let blocks = matching_blocks(&a[ai..aj], &b[bi..bj]);
        result.push(
            blocks
                .into_iter()
                .map(|(x, y, len)| (ai + x, bi + y, len))
                .collect(),
        );
        (ai, bi) = (aj, bj);
    }
    result
}

/// 同期点で列を分割して比較する。同期点は昇順であること
pub fn sync_matching_blocks<T: Eq + Hash + Clone>(
    a: &[T],
    b: &[T],
    syncpoints: &[(usize, usize)],
) -> Vec<Block> {
    let mut blocks: Vec<Block> = segments(a, b, syncpoints)
        .into_iter()
        .flatten()
        .filter(|block| block.2 > 0)
        .collect();
    blocks.push((a.len(), b.len(), 0));
    blocks
}

fn to_opcodes(blocks: impl IntoIterator<Item = Block>) -> Vec<DiffChunk> {
    let (mut i, mut j) = (0, 0);
    let mut opcodes = Vec::new();
    for (ai, bj, len) in blocks {
        let tag = match (i < ai, j < bj) {
            (true, true) => Some(Tag::Replace),
            (true, false) => Some(Tag::Delete),
            (false, true) => Some(Tag::Insert),
            (false, false) => None,
        };
        if let Some(tag) = tag {
            opcodes.push(DiffChunk::new(tag, i, ai, j, bj));
        }
        (i, j) = (ai + len, bj + len);
        if len > 0 {
            opcodes.push(DiffChunk::new(Tag::Equal, ai, i, bj, j));
        }
    }
    opcodes
}

pub fn opcodes<T: Eq + Hash + Clone>(a: &[T], b: &[T]) -> Vec<DiffChunk> {
    to_opcodes(matching_blocks(a, b))
}

pub fn inline_opcodes(a: &[char], b: &[char]) -> Vec<DiffChunk> {
    to_opcodes(inline_matching_blocks(a, b))
}

pub fn difference_opcodes<T: Eq + Hash + Clone>(
    a: &[T],
    b: &[T],
    syncpoints: &[(usize, usize)],
) -> Vec<DiffChunk> {
    let mut chunks = to_opcodes(segments(a, b, syncpoints).into_iter().flatten());
    chunks.retain(|chunk| chunk.tag != Tag::Equal);
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    // 共通部分が飛び飛びの列で、一致区間を検出する
    #[test]
    fn basic() {
        let blocks = matching_blocks(&chars("abcbdefgabcdefg"), &chars("gfabcdefcd"));
        assert_eq!(blocks, [(0, 2, 3), (4, 5, 3), (10, 8, 2), (15, 10, 0)]);
    }

    // 後処理で細切れの一致区間を結合する
    #[test]
    fn postprocess() {
        let blocks = matching_blocks(&chars("abcfabgcd"), &chars("afabcgabgcabcd"));
        assert_eq!(blocks, [(0, 2, 3), (4, 6, 3), (7, 12, 2), (9, 14, 0)]);
    }

    // 行内比較では偶然一致した短い文字列を無視する
    #[test]
    fn inline() {
        let blocks = inline_matching_blocks(
            &chars("red, blue, yellow, white"),
            &chars("black green, hue, white"),
        );
        assert_eq!(blocks, [(17, 16, 7), (24, 23, 0)]);
    }

    // 同期点の有無と個数に応じて一致区間が変わる
    #[test]
    fn syncpoints() {
        let a = chars("012a3456c789");
        let b = chars("0a3412b5678");
        assert_eq!(
            sync_matching_blocks(&a, &b, &[]),
            [(0, 0, 1), (3, 1, 3), (6, 7, 2), (9, 9, 2), (12, 11, 0)]
        );
        assert_eq!(
            sync_matching_blocks(&a, &b, &[(3, 6)]),
            [(0, 0, 1), (1, 4, 2), (6, 7, 2), (9, 9, 2), (12, 11, 0)]
        );
        assert_eq!(
            sync_matching_blocks(&a, &chars("02a341b5678"), &[(3, 2), (8, 6)]),
            [(0, 0, 1), (2, 1, 1), (3, 2, 3), (9, 9, 2), (12, 11, 0)]
        );
    }
}
