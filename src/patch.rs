// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2009-2010, 2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/patchdialog.py を Rust へ移植したもの

use std::rc::Rc;

use gettextrs::gettext;
use gtk::glib;
use sourceview5 as gsv;
use sourceview5::prelude::*;

use crate::config::RESOURCE_BASE;
use crate::dialogs;
use crate::doc::Doc;
use crate::filediff::FileDiff;
use crate::matchers::myers::{Tag, opcodes};
use crate::style;

/// 変更の前後に出力する、一致した行の数
const CONTEXT: usize = 3;

/// 改行を含めて行に分割する。最終行に改行がない場合は、直前の行と同じ改行を補う
fn split_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, c) in text.char_indices() {
        let is_crlf = c == '\r' && text[index + 1..].starts_with('\n');
        if (c == '\n' || c == '\r') && !is_crlf {
            lines.push(text[start..=index].to_string());
            start = index + 1;
        }
    }
    if start < text.len() {
        let newline = lines.last().map_or("\n", |line| {
            &line[line.trim_end_matches(['\r', '\n']).len()..]
        });
        // 空行では trim により前の改行まで含まれることはない(1行に含む改行は1つ)
        let last = format!("{}{newline}", &text[start..]);
        lines.push(last);
    }
    lines
}

fn range(start: usize, end: usize) -> String {
    match end - start {
        1 => format!("{}", start + 1),
        // 空の範囲は、直前の行を指す
        0 => format!("{start},0"),
        length => format!("{},{length}", start + 1),
    }
}

pub fn unified_diff(a: &str, b: &str, name_a: &str, name_b: &str) -> String {
    let (a, b) = (split_lines(a), split_lines(b));
    let chunks: Vec<_> = opcodes(&a, &b)
        .into_iter()
        .filter(|c| c.tag != Tag::Equal)
        .collect();
    if chunks.is_empty() {
        return String::new();
    }
    let mut output = format!("--- {name_a}\n+++ {name_b}\n");
    for hunk in chunks.chunk_by(|x, y| y.start_a - x.end_a <= 2 * CONTEXT) {
        let (first, last) = (hunk[0], hunk[hunk.len() - 1]);
        let before = CONTEXT.min(first.start_a);
        let after = CONTEXT.min(a.len() - last.end_a);
        output += &format!(
            "@@ -{} +{} @@\n",
            range(first.start_a - before, last.end_a + after),
            range(first.start_b - before, last.end_b + after),
        );
        let mut position = first.start_a - before;
        let mut push = |mark: char, lines: &[String]| {
            for line in lines {
                output.push(mark);
                output += line;
            }
        };
        for chunk in hunk {
            push(' ', &a[position..chunk.start_a]);
            push('-', &a[chunk.start_a..chunk.end_a]);
            push('+', &b[chunk.start_b..chunk.end_b]);
            position = chunk.end_a;
        }
        push(' ', &a[position..last.end_a + after]);
    }
    output
}

/// 共通の親フォルダを除いた名前
fn strip_common_prefix(names: &[String]) -> Vec<&str> {
    let first = &names[0];
    let common = first
        .char_indices()
        .map(|(index, c)| index + c.len_utf8())
        .take_while(|&end| names.iter().all(|name| name.starts_with(&first[..end])))
        .last()
        .unwrap_or(0);
    let start = first[..common].rfind('/').map_or(0, |index| index + 1);
    names.iter().map(|name| &name[start..]).collect()
}

#[allow(deprecated)]
pub fn show(diff: &Rc<FileDiff>) {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/patch-dialog.ui"));
    let dialog: gtk::Dialog = builder.object("root").unwrap();
    let right: gtk::CheckButton = builder.object("right_radiobutton").unwrap();
    let reverse: gtk::CheckButton = builder.object("reverse_checkbutton").unwrap();
    let view: gsv::View = builder.object("textview").unwrap();
    for name in ["side_selection_label", "side_selection_box"] {
        let widget: gtk::Widget = builder.object(name).unwrap();
        widget.set_visible(diff.num_panes() == 3);
    }

    let buffer = gsv::Buffer::new(None);
    buffer.set_style_scheme(style::scheme().as_ref());
    buffer.set_language(gsv::LanguageManager::default().language("diff").as_ref());
    view.set_buffer(Some(&buffer));
    view.set_editable(false);

    let contents = diff.contents();
    let update = glib::clone!(
        #[weak]
        right,
        #[weak]
        reverse,
        #[weak]
        buffer,
        move || {
            let (labels, texts): (Vec<_>, Vec<_>) = contents.iter().cloned().unzip();
            let names = strip_common_prefix(&labels);
            let (mut from, mut to) = if right.is_active() { (1, 2) } else { (0, 1) };
            if reverse.is_active() {
                std::mem::swap(&mut from, &mut to);
            }
            buffer.set_text(&unified_diff(
                &texts[from],
                &texts[to],
                names[from],
                names[to],
            ));
        }
    );
    update();
    let update = Rc::new(update);
    for button in [&right, &reverse] {
        let update = update.clone();
        button.connect_toggled(move |_| update());
    }

    let root = diff.root();
    dialog.set_transient_for(root.root().and_downcast::<gtk::Window>().as_ref());
    dialog.connect_response(move |dialog, response| {
        dialog.destroy();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        if response == gtk::ResponseType::Other(1) {
            root.clipboard().set_text(&text);
        } else if response == gtk::ResponseType::Ok {
            glib::spawn_future_local(save(root.clone(), text));
        }
    });
    dialog.present();
}

async fn save(root: gtk::Widget, text: glib::GString) {
    let Some(file) = dialogs::save_as(&gettext("Save Patch"), &root).await else {
        return;
    };
    let result = file
        .replace_contents_future(
            text.to_string(),
            None,
            false,
            gtk::gio::FileCreateFlags::NONE,
        )
        .await;
    if let Err((_, e)) = result {
        dialogs::error(
            &root,
            &gettext("Could not save file %s.").replace("%s", &file.parse_name()),
            &gettext("Couldn’t save file due to:\n%s").replace("%s", e.message()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_is_completed() {
        assert_eq!(split_lines("a\r\nb"), ["a\r\n", "b\r\n"]);
        assert_eq!(split_lines("a"), ["a\n"]);
        assert_eq!(split_lines("a\rb\n"), ["a\r", "b\n"]);
        assert!(split_lines("").is_empty());
    }

    #[test]
    fn output_format() {
        let a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n";
        let b = "1\n2\n3\n4\nx\n6\n7\n8\n9\n10\n11\n12\n13\n";
        let expected = "--- a\n+++ b\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+x\n 6\n 7\n 8\n@@ -10,3 +10,4 @@\n 10\n 11\n 12\n+13\n";
        assert_eq!(unified_diff(a, b, "a", "b"), expected);
        assert_eq!(unified_diff(a, a, "a", "b"), "");
        assert_eq!(
            unified_diff("", "x\n", "a", "b"),
            "--- a\n+++ b\n@@ -0,0 +1 @@\n+x\n"
        );
    }

    #[test]
    fn common_prefix() {
        let names = ["/x/abc/f".to_string(), "/x/abd/f".to_string()];
        assert_eq!(strip_common_prefix(&names), ["abc/f", "abd/f"]);
    }
}
