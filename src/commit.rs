// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2008-2011, 2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/ui/vcdialogs.py と meld/ui/historyentry.py を Rust へ移植したもの

use std::path::PathBuf;

use adw::prelude::*;
use gettextrs::gettext;
use gtk::glib;
use sourceview5::prelude::*;

use crate::config::RESOURCE_BASE;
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
        let path = glib::user_config_dir().join("meld/history.ini");
        let file = glib::KeyFile::new();
        if path.exists()
            && let Err(e) = file.load_from_file(&path, glib::KeyFileFlags::KEEP_COMMENTS)
        {
            glib::g_warning!("meld", "{}: {e}", path.display());
        }
        let messages = (0..HISTORY_LENGTH)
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
    let wrap_paragraph = |paragraph: &str| {
        let mut lines: Vec<String> = Vec::new();
        for word in paragraph.split_whitespace() {
            let word: Vec<char> = word.chars().collect();
            let used = lines.last().map_or(width, |line| line.chars().count());
            if used + 1 + word.len() <= width {
                let line = lines.last_mut().unwrap();
                line.push(' ');
                line.extend(&word);
                continue;
            }
            lines.extend(word.chunks(width).map(|part| part.iter().collect()));
        }
        lines.join("\n")
    };
    text.split("\n\n")
        .map(wrap_paragraph)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// コミットメッセージの入力を求める。中止した場合は None
pub async fn ask_message(
    parent: &impl IsA<gtk::Widget>,
    files: &[String],
    initial: Option<String>,
) -> Option<String> {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/commit-dialog.ui"));
    let dialog: adw::AlertDialog = builder.object("root").unwrap();
    let view: CommitMessageView = builder.object("textview").unwrap();
    let scrolled: gtk::ScrolledWindow = builder.object("message_scrolled_window").unwrap();
    let previous: gtk::DropDown = builder.object("previousentry").unwrap();
    let list: gtk::ListBox = builder.object("changedfiles").unwrap();

    scrolled.set_size_request(text_width(&view, 80), scrolled.height_request());
    for (key, property) in [
        ("vc-show-commit-margin", "show-right-margin"),
        ("vc-commit-margin", "right-margin-position"),
    ] {
        settings().bind(key, &view, property).build();
    }
    let empty = [gettext("No files will be committed")];
    for file in if files.is_empty() { &empty } else { files } {
        list.append(&gtk::Label::builder().label(file).xalign(0.0).build());
    }
    let buffer = view.buffer();
    if let Some(initial) = initial {
        buffer.set_text(&initial);
        buffer.place_cursor(&buffer.start_iter());
    }

    let history = History::load();
    let titles: Vec<&str> = history
        .messages
        .iter()
        .map(|text| text.lines().next().unwrap_or_default())
        .collect();
    previous.set_model(Some(&gtk::StringList::new(&titles)));
    previous.set_selected(gtk::INVALID_LIST_POSITION);
    let messages = history.messages.clone();
    previous.connect_selected_notify(move |previous| {
        if let Some(message) = messages.get(previous.selected() as usize) {
            buffer.set_text(message);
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
    }
}
