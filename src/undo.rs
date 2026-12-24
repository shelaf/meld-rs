// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2011 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/undo.py を Rust へ移植したもの

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    Insert,
    Delete,
}

/// バッファへの1回の編集。offset は文字単位
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub buffer: usize,
    pub offset: usize,
    pub text: String,
    pub kind: EditKind,
}

impl Edit {
    fn inverse(&self) -> Self {
        let kind = match self.kind {
            EditKind::Insert => EditKind::Delete,
            EditKind::Delete => EditKind::Insert,
        };
        Self {
            kind,
            ..self.clone()
        }
    }
}

/// バッファが保存時と同じ内容になる履歴上の位置の範囲。end が None の場合は末尾まで
type Checkpoint = Option<(usize, Option<usize>)>;

/// 保存時と同じ内容かどうかが変化したバッファと、変化後の状態
pub type CheckpointChanges = Vec<(usize, bool)>;

/// 複数バッファの編集を1つの時系列で管理する履歴
///
/// バッファの編集は insert-text などのハンドラを再入させるため、この型はバッファへ触れず、
/// 適用すべき編集を返すに留める。適用中に発生した編集は呼び出し側が記録から除外する。
pub struct UndoSequence {
    entries: Vec<Vec<Edit>>,
    position: usize,
    checkpoints: Vec<Checkpoint>,
    group: Vec<Edit>,
    depth: usize,
}

impl UndoSequence {
    pub fn new(num_buffers: usize) -> Self {
        Self {
            entries: Vec::new(),
            position: 0,
            checkpoints: vec![Some((0, None)); num_buffers],
            group: Vec::new(),
            depth: 0,
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new(self.checkpoints.len());
    }

    pub fn can_undo(&self) -> bool {
        self.position > 0
    }

    pub fn can_redo(&self) -> bool {
        self.position < self.entries.len()
    }

    pub fn begin_group(&mut self) {
        self.depth += 1;
    }

    pub fn end_group(&mut self) -> CheckpointChanges {
        self.depth = self.depth.saturating_sub(1);
        if self.depth > 0 || self.group.is_empty() {
            return Vec::new();
        }
        let group = std::mem::take(&mut self.group);
        self.push(group)
    }

    pub fn add(&mut self, edit: Edit) -> CheckpointChanges {
        if self.depth > 0 {
            self.group.push(edit);
            return Vec::new();
        }
        self.push(vec![edit])
    }

    fn push(&mut self, entry: Vec<Edit>) -> CheckpointChanges {
        let mut changes = Vec::new();
        for buffer in 0..self.checkpoints.len() {
            let affected = entry.iter().any(|edit| edit.buffer == buffer);
            if self.checkpointed(buffer) {
                let start = self.checkpoints[buffer].map_or(0, |(start, _)| start);
                self.checkpoints[buffer] = Some((start, affected.then_some(self.position)));
                if affected {
                    changes.push((buffer, false));
                }
            } else if self.checkpoints[buffer].is_some_and(|(start, _)| start > self.position) {
                // 保存時の状態は、破棄される redo の先にしか存在しない
                self.checkpoints[buffer] = None;
            }
        }
        self.entries.truncate(self.position);
        self.entries.push(entry);
        self.position += 1;
        changes
    }

    /// 適用すべき編集を順に返す
    pub fn undo(&mut self) -> Option<(Vec<Edit>, CheckpointChanges)> {
        let target = self.position.checked_sub(1)?;
        let edits: Vec<Edit> = self.entries[target]
            .iter()
            .rev()
            .map(Edit::inverse)
            .collect();
        let changes = self.move_to(target, &edits);
        Some((edits, changes))
    }

    /// 適用すべき編集を順に返す
    pub fn redo(&mut self) -> Option<(Vec<Edit>, CheckpointChanges)> {
        let edits = self.entries.get(self.position)?.clone();
        let changes = self.move_to(self.position + 1, &edits);
        Some((edits, changes))
    }

    fn move_to(&mut self, target: usize, edits: &[Edit]) -> CheckpointChanges {
        let buffers = 0..self.checkpoints.len();
        let before: Vec<bool> = buffers.clone().map(|b| self.checkpointed(b)).collect();
        self.position = target;
        buffers
            .filter(|&b| edits.iter().any(|edit| edit.buffer == b))
            .filter(|&b| before[b] || self.checkpointed(b))
            .map(|b| (b, self.checkpointed(b)))
            .collect()
    }

    /// 現在の内容を保存済みとして記録する
    pub fn checkpoint(&mut self, buffer: usize) {
        let untouched = |entry: &Vec<Edit>| entry.iter().all(|edit| edit.buffer != buffer);
        let (before, after) = self.entries.split_at(self.position);
        let start = self.position - before.iter().rev().take_while(|e| untouched(e)).count();
        let end = after.iter().position(|e| !untouched(e));
        self.checkpoints[buffer] = Some((start, end.map(|n| self.position + n)));
    }

    pub fn checkpointed(&self, buffer: usize) -> bool {
        self.checkpoints[buffer].is_some_and(|(start, end)| {
            start <= self.position && end.is_none_or(|end| self.position <= end)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn insert(buffer: usize, offset: usize, text: &str) -> Edit {
        Edit {
            buffer,
            offset,
            text: text.to_string(),
            kind: EditKind::Insert,
        }
    }

    fn apply(buffers: &mut [Vec<char>], edits: &[Edit]) {
        for edit in edits {
            let text: Vec<char> = edit.text.chars().collect();
            let buffer = &mut buffers[edit.buffer];
            match edit.kind {
                EditKind::Insert => drop(buffer.splice(edit.offset..edit.offset, text)),
                EditKind::Delete => {
                    let removed: Vec<char> = buffer
                        .drain(edit.offset..edit.offset + text.len())
                        .collect();
                    assert_eq!(removed, text);
                }
            }
        }
    }

    // グループ内の編集は入れ子でも1操作として扱い、空のグループは記録しない
    #[test]
    fn grouping() {
        let mut undo = UndoSequence::new(1);
        undo.begin_group();
        assert_eq!(undo.end_group(), []);
        assert!(!undo.can_undo());

        undo.begin_group();
        undo.add(insert(0, 0, "a"));
        undo.begin_group();
        undo.add(insert(0, 1, "b"));
        assert_eq!(undo.end_group(), []);
        assert_eq!(undo.end_group(), [(0, false)]);

        let (edits, changes) = undo.undo().unwrap();
        assert_eq!(
            edits,
            [insert(0, 1, "b").inverse(), insert(0, 0, "a").inverse()]
        );
        assert_eq!(changes, [(0, true)]);
        assert!(!undo.can_undo() && undo.can_redo());
    }

    // 保存後に redo で内容が変わった場合は、未変更と判定しない
    #[test]
    fn redo_after_checkpoint() {
        let mut undo = UndoSequence::new(2);
        undo.add(insert(0, 0, "a"));
        undo.add(insert(1, 0, "b"));
        undo.undo();
        undo.undo();
        undo.checkpoint(0);
        assert_eq!(undo.redo().unwrap().1, [(0, false)]);
        assert!(!undo.checkpointed(0));
    }

    // 乱数で操作を繰り返し、未変更の判定と実際の内容、undo/redo の往復を照合する
    #[test]
    fn random_operations() {
        let mut state = 1u64;
        let mut random = |n: usize| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize % n
        };
        for _ in 0..300 {
            let mut undo = UndoSequence::new(3);
            let mut buffers = vec![Vec::new(); 3];
            let mut saved = buffers.clone();
            let mut modified = [false; 3];
            for step in 0..60 {
                let changes = match random(8) {
                    0..=2 => {
                        let buffer = random(3);
                        // 内容が偶然一致しないように、挿入する文字を毎回変える
                        let text = char::from_u32(0x4e00 + step).unwrap().to_string();
                        let edit = insert(buffer, random(buffers[buffer].len() + 1), &text);
                        apply(&mut buffers, std::slice::from_ref(&edit));
                        undo.add(edit)
                    }
                    3 | 4 => undo.undo().map_or(Vec::new(), |(edits, changes)| {
                        apply(&mut buffers, &edits);
                        changes
                    }),
                    5 | 6 => undo.redo().map_or(Vec::new(), |(edits, changes)| {
                        apply(&mut buffers, &edits);
                        changes
                    }),
                    _ => {
                        let buffer = random(3);
                        undo.checkpoint(buffer);
                        saved[buffer] = buffers[buffer].clone();
                        vec![(buffer, true)]
                    }
                };
                for (buffer, checkpointed) in changes {
                    modified[buffer] = !checkpointed;
                }
                for buffer in 0..3 {
                    let same = buffers[buffer] == saved[buffer];
                    assert_eq!(undo.checkpointed(buffer), same);
                    assert_eq!(modified[buffer], !same);
                }
            }
        }
    }
}
