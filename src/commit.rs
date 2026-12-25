// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2008-2011, 2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/vcdialogs.py と meld/ui/historyentry.py を Rust へ移植したもの

use std::collections::VecDeque;
use std::iter;
use std::path::PathBuf;
use std::sync::LazyLock;

use adw::prelude::*;
use fancy_regex::Regex;
use gtk::{glib, pango};
use sourceview5::prelude::*;

use crate::config::{RESOURCE_BASE, USER_FOLDER};
use crate::settings::settings;
use crate::vcview::text_width;
use crate::widgets::source_view::CommitMessageView;

const HISTORY_GROUP: &str = "commit-messages";
const HISTORY_LENGTH: usize = 10;

/// 最近使用したメッセージ。Meld の Python 版と同じ形式で保存する
struct History {
    file: glib::KeyFile,
    path: PathBuf,
    messages: Vec<String>,
}

impl History {
    fn load() -> Self {
        let path = glib::user_config_dir()
            .join(USER_FOLDER)
            .join("history.ini");
        let file = glib::KeyFile::new();
        if path.exists()
            && let Err(e) = file.load_from_file(&path, glib::KeyFileFlags::KEEP_COMMENTS)
        {
            glib::g_warning!("meld", "{}: {e}", path.display());
        }
        let messages = (0..HISTORY_LENGTH - 1)
            .filter_map(|i| file.value(HISTORY_GROUP, &format!("item{i}")).ok())
            .map(|text| unescape(&text))
            .collect();
        Self {
            file,
            path,
            messages,
        }
    }

    fn add(mut self, message: &str) {
        // 短いメッセージは再利用されないとみなす
        if message.chars().count() <= 3 {
            return;
        }
        self.messages.retain(|known| known != message);
        self.messages.insert(0, message.into());
        self.messages.truncate(HISTORY_LENGTH);
        for (i, message) in self.messages.iter().enumerate() {
            self.file
                .set_value(HISTORY_GROUP, &format!("item{i}"), &escape(message));
        }
        let folder = self.path.parent().map_or(Ok(()), std::fs::create_dir_all);
        let result = folder.map_err(|e| e.to_string());
        if let Err(e) = result.and_then(|()| {
            self.file
                .save_to_file(&self.path)
                .map_err(|e| e.to_string())
        }) {
            glib::g_warning!("meld", "{}: {e}", self.path.display());
        }
    }
}

/// Python の unicode-escape と同じ形式にする
fn escape(text: &str) -> String {
    let mut result = String::new();
    for c in text.chars() {
        match c {
            '\\' => result += "\\\\",
            '\n' => result += "\\n",
            '\r' => result += "\\r",
            '\t' => result += "\\t",
            ' '..='~' => result.push(c),
            _ if u32::from(c) < 0x100 => result += &format!("\\x{:02x}", u32::from(c)),
            _ if u32::from(c) < 0x10000 => result += &format!("\\u{:04x}", u32::from(c)),
            _ => result += &format!("\\U{:08x}", u32::from(c)),
        }
    }
    result
}

fn unescape(text: &str) -> String {
    let mut result = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            result.push(c);
            continue;
        }
        let length = match chars.next() {
            Some('n') => {
                result.push('\n');
                continue;
            }
            Some('r') => {
                result.push('\r');
                continue;
            }
            Some('t') => {
                result.push('\t');
                continue;
            }
            Some('x') => 2,
            Some('u') => 4,
            Some('U') => 8,
            other => {
                result.extend(other);
                continue;
            }
        };
        let digits: String = chars.by_ref().take(length).collect();
        result.extend(
            u32::from_str_radix(&digits, 16)
                .ok()
                .and_then(char::from_u32),
        );
    }
    result
}

/// 空行で区切られた段落ごとに、width 文字以内で改行する
fn wrap(text: &str, width: usize) -> String {
    text.split("\n\n")
        .map(|paragraph| wrap_lines(paragraph, width).join("\n"))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// タブを8文字ごとの位置まで空白で埋め、その他の空白文字も1つの空白に置き換える
fn normalize_whitespace(text: &str) -> String {
    let mut result = String::new();
    let mut column = 0;
    for c in text.chars() {
        let width = if c == '\t' { 8 - column % 8 } else { 1 };
        match c {
            '\t' | '\n' | '\r' | '\x0b' | '\x0c' => result.extend(iter::repeat_n(' ', width)),
            _ => result.push(c),
        }
        column = if matches!(c, '\n' | '\r') {
            0
        } else {
            column + width
        };
    }
    result
}

/// Python の textwrap.wrap と同じ規則で改行する
pub fn wrap_lines(text: &str, width: usize) -> Vec<String> {
    // textwrap.TextWrapper.wordsep_re と同じ。空白、単語、ハイフンの後、ダッシュの前後で区切る
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#" +|(?<=[\w!"'&.,?])-{2,}(?=\w)"#,
            r"|[^ ]+?(?:-(?:(?<=[^\d\W]{2}-)|(?<=[^\d\W]-[^\d\W]-))(?=[^\d\W]-?[^\d\W])",
            r#"|(?= |\z)|(?<=[\w!"'&.,?])(?=-{2,}\w))"#,
        ))
        .unwrap()
    });
    let text = normalize_whitespace(text);
    let mut chunks: VecDeque<Vec<char>> = VecDeque::new();
    let mut end = 0;
    for found in SEPARATOR.find_iter(&text).flatten() {
        chunks.push_back(text[end..found.start()].chars().collect());
        chunks.push_back(found.as_str().chars().collect());
        end = found.end();
    }
    chunks.push_back(text[end..].chars().collect());
    chunks.retain(|chunk| !chunk.is_empty());

    let is_blank = |chunk: &[char]| chunk.iter().all(|c| c.is_whitespace());
    let mut lines: Vec<String> = Vec::new();
    while !chunks.is_empty() {
        if !lines.is_empty() && is_blank(&chunks[0]) {
            chunks.pop_front();
        }
        let mut line: Vec<Vec<char>> = Vec::new();
        let mut used = 0;
        while chunks.front().is_some_and(|c| used + c.len() <= width) {
            let chunk = chunks.pop_front().unwrap();
            used += chunk.len();
            line.push(chunk);
        }
        // 1行に収まらない語は、現在の行の残りに詰める
        let space = width - used;
        if let Some(chunk) = chunks.front_mut().filter(|c| c.len() > width && space > 0) {
            let hyphen = chunk[..space].iter().rposition(|&c| c == '-');
            let hyphen = hyphen.filter(|&index| chunk[..index].iter().any(|&c| c != '-'));
            let rest = chunk.split_off(hyphen.map_or(space, |index| index + 1));
            line.push(std::mem::replace(chunk, rest));
        }
        line.pop_if(|chunk| is_blank(chunk));
        if !line.is_empty() {
            lines.push(line.concat().into_iter().collect());
        }
    }
    lines
}

/// コミットメッセージの入力を求める。中止した場合は None
// DropDown は、項目を選択していない場合に空欄ではなく「(なし)」と表示する
#[allow(deprecated)]
pub async fn ask_message(
    parent: &impl IsA<gtk::Widget>,
    files: &[String],
    initial: Option<String>,
) -> Option<String> {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/commit-dialog.ui"));
    let dialog: adw::AlertDialog = builder.object("root").unwrap();
    let view: CommitMessageView = builder.object("textview").unwrap();
    let scrolled: gtk::ScrolledWindow = builder.object("message_scrolled_window").unwrap();
    let previous: gtk::ComboBox = builder.object("previousentry").unwrap();
    let list: gtk::ListBox = builder.object("changedfiles").unwrap();

    scrolled.set_size_request(text_width(&view, 80), scrolled.height_request());
    for (key, property) in [
        ("vc-show-commit-margin", "show-right-margin"),
        ("vc-commit-margin", "right-margin-position"),
    ] {
        settings().bind(key, &view, property).build();
    }
    for file in files {
        list.append(&gtk::Label::builder().label(file).xalign(0.0).build());
    }
    let buffer = view.buffer();
    if let Some(initial) = initial {
        buffer.set_text(&initial);
        buffer.place_cursor(&buffer.start_iter());
    }

    let history = History::load();
    let titles = gtk::ListStore::new(&[glib::Type::STRING]);
    for message in &history.messages {
        let title = message.lines().next().unwrap_or_default();
        titles.insert_with_values(None, &[(0, &title)]);
    }
    let renderer = gtk::CellRendererText::builder()
        .width_chars(60)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    previous.pack_start(&renderer, true);
    previous.add_attribute(&renderer, "text", 0);
    previous.set_model(Some(&titles));
    let messages = history.messages.clone();
    previous.connect_changed(move |previous| {
        if let Some(index) = previous.active() {
            buffer.set_text(&messages[index as usize]);
        }
    });

    dialog.set_focus(Some(&view));
    if dialog.choose_future(Some(parent)).await != "commit" {
        return None;
    }
    let buffer = view.buffer();
    let mut message = buffer
        .text(&buffer.start_iter(), &buffer.end_iter(), false)
        .to_string();
    if view.shows_right_margin() && settings().boolean("vc-break-commit-message") {
        message = wrap(&message, view.right_margin_position() as usize);
    }
    if !message.trim().is_empty() {
        history.add(&message);
    }
    Some(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping() {
        let text = "a\\b\n\tあé𠮷 = 1";
        assert_eq!(escape(text), r"a\\b\n\t\u3042\xe9\U00020bb7 = 1");
        assert_eq!(unescape(&escape(text)), text);
    }

    #[test]
    fn wrapping() {
        assert_eq!(wrap("aaa bbb ccc", 7), "aaa bbb\nccc");
        assert_eq!(wrap("a\nb\n\nabcdefgh i", 4), "a b\n\nabcd\nefgh\ni");
        assert_eq!(wrap("", 7), "");
        // 連続する空白、ハイフンの後、長い語、タブ、ダッシュ
        assert_eq!(wrap("a  b c", 4), "a  b\nc");
        assert_eq!(wrap("well-known fact", 6), "well-\nknown\nfact");
        assert_eq!(wrap("ab cdefghij", 5), "ab cd\nefghi\nj");
        assert_eq!(wrap("a\tb", 20), "a       b");
        assert_eq!(wrap("one--two", 5), "one--\ntwo");
    }
}
