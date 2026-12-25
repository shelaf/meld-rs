// SPDX-License-Identifier: GPL-2.0-or-later
// GTK は1つのスレッドからしか使用できないため、画面が必要なテストは1つの関数から順に実行する

// フォルダ比較などの一覧は gtk::TreeView を使用している
#![allow(deprecated)]

use std::cell::Cell;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use fancy_regex::Regex;
use gtk::{gio, glib};
use meld::app::ACCELERATORS;
use meld::buffer::{FilteredLines, MeldBuffer, RawLines};
use meld::doc::{DiffOptions, Doc};
use meld::filediff::FileDiff;
use meld::filters::FilterType;
use meld::matchers::differ::LineSource;
use meld::recent::RecentType;
use meld::window::Window;
use meld::{archive, config, preferences, recent, settings, style, widgets};

fn lines(source: &impl LineSource, start: usize, end: usize) -> Vec<String> {
    source
        .lines(start..end)
        .iter()
        .map(|line| line.to_string())
        .collect()
}

// 範囲外を含む行の取得と、挿入・削除後のキャッシュの整合
fn buffer_lines() {
    let buffer = MeldBuffer::default();
    buffer.set_text(
        &(0..=10)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n"),
    );
    let raw = RawLines(buffer.clone());
    assert_eq!(lines(&raw, 0, 2), ["0", "1"]);
    assert_eq!(lines(&raw, 9, 9999), ["9", "10"]);
    assert!(lines(&raw, 11, 12).is_empty());

    buffer.insert(&mut buffer.iter_at_line_or_eof(5), "hey\nthings");
    assert_eq!(lines(&raw, 4, 8), ["4", "hey", "things5", "6"]);
    buffer.delete(
        &mut buffer.iter_at_line_or_eof(5),
        &mut buffer.iter_at_line_or_eof(7),
    );
    assert_eq!(lines(&raw, 4, 7), ["4", "6", "7"]);
    assert_eq!(raw.line_count(), lines(&raw, 0, usize::MAX).len());
}

// 空のバッファは0行とし、行数の増減もそれに合わせる
fn empty_buffer() {
    let buffer = MeldBuffer::default();
    let raw = RawLines(buffer.clone());
    assert_eq!((raw.line_count(), lines(&raw, 0, 1).len()), (0, 0));
    let count = Rc::new(Cell::new(0));
    buffer.set_edit_hook({
        let count = count.clone();
        move |_, edit| count.set(count.get() + edit.line_delta)
    });
    for (text, expected) in [("a", 1), ("", 0), ("\n", 2), ("a\nb\nc", 3), ("", 0)] {
        buffer.set_text(text);
        assert_eq!(
            (raw.line_count(), count.get()),
            (expected, expected as isize)
        );
    }
}

// 改行コードの種類によらず、行の内容に改行を含めない
fn buffer_newlines() {
    let buffer = MeldBuffer::default();
    buffer.set_text("a\r\nb\rc\nd");
    assert_eq!(lines(&RawLines(buffer), 0, 9), ["a", "b", "c", "d"]);
}

// フィルタの一致部分を除去し、除去した範囲を淡色で表示する
fn buffer_filters() {
    let buffer = MeldBuffer::default();
    buffer.set_text("あx # y\nz");
    buffer.set_filters(vec![Regex::new("(?m)#.*").unwrap()]);
    assert_eq!(lines(&FilteredLines(buffer.clone()), 0, 9), ["あx ", "z"]);
    assert_eq!(lines(&RawLines(buffer.clone()), 0, 1), ["あx # y"]);
    let tag = buffer.tag_table().lookup("dimmed").unwrap();
    let dimmed: String = (0..8)
        .map(|i| {
            if buffer.iter_at_offset(i).has_tag(&tag) {
                '#'
            } else {
                '.'
            }
        })
        .collect();
    assert_eq!(dimmed, "...###..");
}

// 同梱の配色から、透過色を含むすべての色を取得できる
fn theme_colors() {
    for scheme in [
        "meld-base",
        "meld-dark",
        "classic",
        "Adwaita",
        "存在しない配色",
    ] {
        style::load_scheme(scheme);
    }
    style::load_scheme("meld-base");
    assert_eq!(style::theme().current_line.alpha(), 0.25);
}

/// 条件が成立するまで、画面の処理を進める
#[track_caller]
fn wait(what: &str, mut is_done: impl FnMut() -> bool) {
    let context = glib::MainContext::default();
    let start = Instant::now();
    while !is_done() {
        assert!(start.elapsed() < Duration::from_secs(5), "時間切れ: {what}");
        if !context.iteration(false) {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[track_caller]
fn wait_idle(doc: &Rc<dyn Doc>) {
    let context = glib::MainContext::default();
    wait("処理の完了", || !doc.base().is_busy());
    // 処理の完了後に予約された処理も実行する
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(200) || doc.base().is_busy() {
        context.iteration(false);
    }
}

fn descendants<T: IsA<gtk::Widget>>(root: &impl IsA<gtk::Widget>) -> Vec<T> {
    let mut found = Vec::new();
    let mut child = root.first_child();
    while let Some(widget) = child {
        found.extend(widget.downcast_ref::<T>().cloned());
        found.extend(descendants(&widget));
        child = widget.next_sibling();
    }
    found
}

/// 読み込みが完了し、編集できる状態になったペイン
fn editor(root: &gtk::Widget, pane: usize) -> Option<sourceview5::View> {
    let views = descendants::<sourceview5::View>(root);
    let id = format!("textview{pane}");
    let is_pane = |view: &sourceview5::View| view.buildable_id().is_some_and(|name| name == id);
    views
        .into_iter()
        .find(|view| is_pane(view) && view.is_sensitive())
}

#[track_caller]
fn click(root: &impl IsA<gtk::Widget>, label: &str) {
    let buttons = descendants::<gtk::Button>(root);
    let button = buttons
        .iter()
        .find(|button| button.label().is_some_and(|text| text == label));
    button
        .unwrap_or_else(|| panic!("ボタンがない: {label}"))
        .emit_clicked();
}

#[track_caller]
fn run(doc: &Rc<dyn Doc>, action: &str) {
    assert!(
        doc.base().actions.is_action_enabled(action),
        "無効な操作: {action}"
    );
    doc.base().actions.activate_action(action, None);
}

#[track_caller]
fn open(window: &Rc<Window>, paths: &[&Path]) -> Rc<dyn Doc> {
    let files = paths
        .iter()
        .map(|path| Some(gio::File::for_path(path)))
        .collect();
    let opened = window.open(files, DiffOptions::default(), true);
    let doc = glib::MainContext::default()
        .block_on(opened)
        .unwrap()
        .unwrap();
    wait_idle(&doc);
    doc
}

#[track_caller]
fn dialog(window: &Rc<Window>) -> adw::Dialog {
    wait("ダイアログの表示", || {
        window.window.visible_dialog().is_some()
    });
    window.window.visible_dialog().unwrap()
}

/// 名前の列に表示される文字列で行を選択する
#[track_caller]
fn select(view: &gtk::TreeView, name: &str) {
    view.expand_all();
    let mut found = None;
    let model = view.model().unwrap();
    let column = view.column(0).unwrap();
    model.foreach(|model, path, iter| {
        column.cell_set_cell_data(model, iter, false, false);
        let mut texts = column
            .cells()
            .into_iter()
            .filter_map(|cell| cell.downcast().ok());
        let is_match = |cell: gtk::CellRendererText| cell.text().is_some_and(|text| text == name);
        if texts.any(is_match) {
            found = Some(path.clone());
        }
        found.is_some()
    });
    let path = found.unwrap_or_else(|| panic!("行がない: {name}"));
    view.grab_focus();
    TreeViewExt::set_cursor(view, &path, None, false);
}

fn sh(folder: &Path, script: &str) -> String {
    let output = Command::new("sh")
        .args(["-c", script])
        .current_dir(folder)
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

fn file_comparison(window: &Rc<Window>, folder: &Path) {
    let (left, right) = (folder.join("left.txt"), folder.join("right.txt"));
    fs::write(&left, "a\nb\nc\nd\ne\n").unwrap();
    fs::write(&right, "a\nB\nc\nd\n").unwrap();
    let doc = open(window, &[&left, &right]);
    let any: Rc<dyn std::any::Any> = doc.clone();
    let diff = any.downcast::<FileDiff>().unwrap();
    // 末尾の改行は GtkSourceView が暗黙に扱うため、画面上の内容には含まれない
    let text = |pane: usize| diff.contents()[pane].1.to_string();
    assert_eq!(
        (text(0), text(1)),
        ("a\nb\nc\nd\ne".into(), "a\nB\nc\nd".into())
    );

    // 文字コードと言語の選択欄には、検索欄の案内文を表示する
    let hints: Vec<_> = descendants::<gtk::SearchEntry>(&doc.root())
        .iter()
        .filter_map(|entry| entry.placeholder_text())
        .collect();
    for hint in ["Search text encoding…", "Search highlight mode…"] {
        assert!(hints.iter().any(|text| text == hint), "{hint}");
    }

    let editors = [0, 1].map(|pane| editor(&doc.root(), pane).unwrap());
    editors[0].grab_focus();
    wait_idle(&doc);
    run(&doc, "next-change");
    wait_idle(&doc);
    run(&doc, "file-push-right");
    assert_eq!(text(1), "a\nb\nc\nd");
    run(&doc, "undo");
    assert_eq!(text(1), "a\nB\nc\nd");
    run(&doc, "redo");
    assert_eq!(text(1), "a\nb\nc\nd");
    run(&doc, "save-all");
    wait("保存", || {
        fs::read_to_string(&right).unwrap() == "a\nb\nc\nd\n"
    });
    wait_idle(&doc);

    // 未保存の変更がある場合は確認を表示し、取り消すとタブを閉じない
    let buffer = editors[1].buffer();
    buffer.insert(&mut buffer.start_iter(), "new\n");
    wait_idle(&doc);
    let is_closed = Rc::new(Cell::new(false));
    window.on_tab_closed(&doc, {
        let is_closed = is_closed.clone();
        move || is_closed.set(true)
    });
    doc.request_close();
    let confirm = dialog(window);
    click(&confirm, "_Cancel");
    wait("確認を閉じる", || {
        window.window.visible_dialog().is_none()
    });
    wait_idle(&doc);
    assert!(!is_closed.get());
    doc.request_close();
    click(&dialog(window), "_Discard");
    wait("タブを閉じる", || is_closed.get());
    assert_eq!(fs::read_to_string(&right).unwrap(), "a\nb\nc\nd\n");
}

// 片側にしか存在しないファイルを開いた場合も、空のペインと入れ替えられる
fn swap_with_empty_pane(window: &Rc<Window>, folder: &Path) {
    let (left, right) = (folder.join("swap-l"), folder.join("swap-r"));
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    let path = left.join("only.txt");
    fs::write(&path, "only\n").unwrap();
    // 編集できないファイルと入れ替えた後も、空のペインは編集できる
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    let folders = open(window, &[&left, &right]);
    let views = descendants::<gtk::TreeView>(&folders.root());
    select(&views[0], "only.txt");
    wait_idle(&folders);
    run(&folders, "folder-compare");
    wait_idle(&folders);
    let tabs = descendants::<adw::TabView>(&window.window).remove(0);
    let page = tabs.selected_page().unwrap();
    wait("読み込み", || editor(&page.child(), 1).is_some());
    let state = || {
        wait("読み込み", || editor(&page.child(), 1).is_some());
        [0, 1].map(|pane| {
            let view = editor(&page.child(), pane).unwrap();
            let buffer = view.buffer();
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            (text.to_string(), view.is_editable())
        })
    };
    let swap = || {
        WidgetExt::activate_action(&page.child(), "view.swap-2-panes", None).unwrap();
        wait_idle(&folders);
        assert!(window.window.visible_dialog().is_none());
    };
    let (file, empty) = (("only".to_string(), false), (String::new(), true));
    assert_eq!(state(), [file.clone(), empty.clone()]);
    swap();
    assert_eq!(state(), [empty.clone(), file.clone()]);
    let title = page.title();
    assert!(
        title.starts_with("<unnamed> — ") && title.ends_with("only.txt"),
        "{title}"
    );
    swap();
    assert_eq!(state(), [file, empty]);

    // 空のペインに未保存の内容がある場合は、失われないように入れ替えない
    editor(&page.child(), 1).unwrap().buffer().set_text("new");
    WidgetExt::activate_action(&page.child(), "view.swap-2-panes", None).unwrap();
    let confirmation = || {
        let windows = gtk::Window::list_toplevels().into_iter();
        windows
            .filter_map(|window| window.downcast::<gtk::MessageDialog>().ok())
            .find(|dialog| dialog.is_visible())
    };
    wait("破棄の確認", || confirmation().is_some());
    confirmation().unwrap().response(gtk::ResponseType::Cancel);
    wait("確認の終了", || confirmation().is_none());
    assert_eq!(state()[1].0, "new");
    // 取り消した後は、再び入れ替えられる
    editor(&page.child(), 1).unwrap().grab_focus();
    WidgetExt::activate_action(&page.child(), "view.undo", None).unwrap();
    wait("取り消し", || state()[1].0.is_empty());
    swap();
    assert_eq!(state()[1].0, "only");
    tabs.close_page(&page);
    wait_idle(&folders);
    folders.request_close();
}

// 存在しない側は0行とみなし、空行を含むファイルの全体を1つの追加として扱う
fn missing_file(window: &Rc<Window>, folder: &Path) {
    let path = folder.join("missing-l.txt");
    fs::write(&path, "a\n\nb\n").unwrap();
    let files = vec![Some(gio::File::for_path(&path)), None];
    let doc = glib::MainContext::default()
        .block_on(window.open(files, DiffOptions::default(), true))
        .unwrap()
        .unwrap();
    wait_idle(&doc);
    let any: Rc<dyn std::any::Any> = doc.clone();
    let diff = any.downcast::<FileDiff>().unwrap();
    let text = |pane: usize| diff.contents()[pane].1.to_string();
    let is_identical = || {
        descendants::<gtk::Label>(&doc.root())
            .iter()
            .any(|label| label.is_mapped() && label.text() == "Files are identical")
    };
    editor(&doc.root(), 0).unwrap().grab_focus();
    wait_idle(&doc);
    assert!(!is_identical());
    run(&doc, "file-push-right");
    wait_idle(&doc);
    assert_eq!(text(1), "a\n\nb");
    wait("一致の表示", is_identical);
    run(&doc, "undo");
    wait_idle(&doc);
    assert_eq!(text(1), "");
    assert!(!is_identical());
    // 追加された変更を削除すると、両側とも空になる
    run(&doc, "file-delete");
    wait_idle(&doc);
    assert_eq!(text(0), "");
    wait("一致の表示", is_identical);
    run(&doc, "undo");
    doc.request_close();
}

// 行の多いフォルダ比較が行の高さを計測している間も、ファイルの読み込みは待たされない
fn loading_while_measuring(window: &Rc<Window>, folder: &Path) {
    let path = folder.join("busy.txt");
    fs::write(&path, "busy\n").unwrap();
    let files = vec![Some(gio::File::for_path(&path)), None];
    let doc = glib::MainContext::default()
        .block_on(window.open(files, DiffOptions::default(), true))
        .unwrap()
        .unwrap();
    // GtkTreeView は、描画に次ぐ優先度で計測を続ける
    let priority = glib::Priority::from(gtk::gdk::PRIORITY_REDRAW as i32 + 5);
    let measuring = glib::idle_add_local_full(priority, || glib::ControlFlow::Continue);
    wait_idle(&doc);
    wait("読み込み", || editor(&doc.root(), 1).is_some());
    measuring.remove();
    doc.request_close();
}

// 他のタブの処理や、行内の比較が続いている間も、処理中の表示を維持する
fn busy_indicator(window: &Rc<Window>, folder: &Path) {
    let spinner = descendants::<gtk::Spinner>(&window.window).remove(0);
    let can_stop = || window.window.is_action_enabled("stop");
    let paths = ["indicator-l", "indicator-r"].map(|name| folder.join(name));
    for (path, seed) in paths.iter().zip([7, 11]) {
        let line = |i: usize| format!("{}\n", (i * i * seed) % 9973);
        fs::write(path, (0..800).map(line).collect::<String>()).unwrap();
    }

    let other = open(window, &[&paths[0], &paths[0]]);
    let job = other.base().start_job();
    assert!(spinner.is_visible() && can_stop());
    let doc = open(window, &[&paths[0], &paths[0]]);
    assert!(spinner.is_visible() && !can_stop());
    other.base().finish_job(&job);
    assert!(!spinner.is_visible());
    doc.request_close();
    other.request_close();

    for stop in [false, true] {
        let files = paths
            .iter()
            .map(|path| Some(gio::File::for_path(path)))
            .collect();
        let doc = glib::MainContext::default()
            .block_on(window.open(files, DiffOptions::default(), true))
            .unwrap()
            .unwrap();
        wait("読み込み", || editor(&doc.root(), 1).is_some());
        let buffer = editor(&doc.root(), 1).unwrap().buffer();
        let tag = buffer.tag_table().lookup("inline").unwrap();
        let is_highlighted = || {
            let mut iter = buffer.start_iter();
            iter.has_tag(&tag) || iter.forward_to_tag_toggle(Some(&tag))
        };
        assert!(!is_highlighted() && spinner.is_visible() && can_stop());
        if stop {
            gio::prelude::ActionGroupExt::activate_action(&window.window, "stop", None);
            assert!(!spinner.is_visible() && !can_stop());
        }
        wait_idle(&doc);
        assert!(!spinner.is_visible());
        assert_eq!(is_highlighted(), !stop);
        doc.request_close();
    }
}

fn file_diff(doc: &Rc<dyn Doc>) -> Rc<FileDiff> {
    let any: Rc<dyn std::any::Any> = doc.clone();
    any.downcast::<FileDiff>().unwrap()
}

#[track_caller]
fn insert(doc: &Rc<dyn Doc>, pane: usize, text: &str) {
    let buffer = editor(&doc.root(), pane).unwrap().buffer();
    buffer.insert(&mut buffer.start_iter(), text);
}

fn unsaved_changes(window: &Rc<Window>, folder: &Path) {
    let paths = ["unsaved-l", "unsaved-r"].map(|name| folder.join(name));
    let read = |pane: usize| fs::read_to_string(&paths[pane]).unwrap();
    let open_edited = || {
        for path in &paths {
            fs::write(path, "a\n").unwrap();
        }
        let doc = open(window, &[&paths[0], &paths[1]]);
        insert(&doc, 0, "l\n");
        insert(&doc, 1, "r\n");
        wait_idle(&doc);
        let is_closed = Rc::new(Cell::new(false));
        window.on_tab_closed(&doc, {
            let is_closed = is_closed.clone();
            move || is_closed.set(true)
        });
        (doc, is_closed)
    };

    // 保存の対象から外したペインの変更は、破棄せずにタブに残す
    let (doc, is_closed) = open_edited();
    doc.request_close();
    let confirm = dialog(window);
    descendants::<gtk::CheckButton>(&confirm)[1].set_active(false);
    click(&confirm, "_Save");
    wait("左の保存", || read(0) == "l\na\n");
    wait_idle(&doc);
    assert_eq!((is_closed.get(), read(1).as_str()), (false, "a\n"));

    // ディスク上で変更されたファイルは、上書きを確認して保存した後にタブを閉じる
    std::thread::sleep(Duration::from_millis(20));
    fs::write(&paths[1], "changed\n").unwrap();
    let has_button = |label: &str| {
        let buttons = descendants::<gtk::Button>(&doc.root());
        buttons
            .iter()
            .any(|button| button.label().is_some_and(|text| text == label))
    };
    wait("変更の通知", || has_button("_Reload"));
    doc.request_close();
    click(&dialog(window), "_Save");
    wait("上書きの確認", || has_button("Save Anyway"));
    click(&doc.root(), "Save Anyway");
    wait("タブを閉じる", || is_closed.get());
    assert_eq!(read(1), "r\na\n");

    // 他のペインの読み込みに失敗した場合も、未保存の変更の確認と保存ができる
    let long = folder.join("long");
    fs::write(&long, "x".repeat(20000)).unwrap();
    let (doc, is_closed) = open_edited();
    file_diff(&doc).set_files(vec![None, Some(gio::File::for_path(&long))], Vec::new());
    wait_idle(&doc);
    assert!(editor(&doc.root(), 0).is_none());
    doc.request_close();
    click(&dialog(window), "_Cancel");
    wait_idle(&doc);
    assert!(!is_closed.get());
    // 更新すると比較と編集が可能になるが、途中までの内容で元のファイルは上書きしない
    run(&doc, "refresh");
    wait_idle(&doc);
    assert!(editor(&doc.root(), 0).unwrap().is_editable());
    assert!(!editor(&doc.root(), 1).unwrap().is_editable());
    doc.request_close();
    click(&dialog(window), "_Save");
    wait("タブを閉じる", || is_closed.get());
    assert_eq!(read(0), "l\na\n");
    assert_eq!(fs::read(&long).unwrap().len(), 20000);
}

fn slow_comparison(window: &Rc<Window>, folder: &Path) {
    // 同じ行が多数ある無関係な内容の比較には、長い時間を要する
    let mut seed = 1u32;
    let paths = ["slow-l", "slow-r"].map(|name| {
        let lines = (0..2500).map(|_| {
            seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
            format!("{}\n", (seed >> 16) % 500)
        });
        let path = folder.join(name);
        fs::write(&path, lines.collect::<String>()).unwrap();
        path
    });
    let files = || paths.iter().map(|path| Some(gio::File::for_path(path)));
    let doc = open(window, &[&paths[0], &paths[1]]);
    let is_editable = || editor(&doc.root(), 0).is_some();
    assert!(is_editable());

    // 計算中も画面は応答し、停止と再実行ができる
    let start = Instant::now();
    run(&doc, "refresh");
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(doc.base().is_busy() && !is_editable());
    doc.stop();
    wait("停止", || !doc.base().is_busy());
    run(&doc, "refresh");
    wait_idle(&doc);
    assert!(is_editable());
    assert!(doc.base().actions.is_action_enabled("next-change"));

    // 読み込みは停止の対象とせず、途中までの内容を残さない
    file_diff(&doc).set_files(files().collect(), Vec::new());
    doc.stop();
    wait_idle(&doc);
    assert!(is_editable());
    assert_eq!(
        file_diff(&doc).contents()[0].1.trim_end(),
        fs::read_to_string(&paths[0]).unwrap().trim_end()
    );
    doc.request_close();
}

fn syntax_highlighting(window: &Rc<Window>, folder: &Path) {
    let path = folder.join("syntax.py");
    fs::write(&path, "import os\n").unwrap();
    let doc = open(window, &[&path, &path]);
    let is_enabled = || {
        let buffer = editor(&doc.root(), 0).unwrap().buffer();
        buffer.property::<bool>("highlight-syntax")
    };
    assert!(is_enabled());
    settings::settings()
        .set_boolean("highlight-syntax", false)
        .unwrap();
    assert!(!is_enabled());
    settings::settings().reset("highlight-syntax");
    doc.request_close();
}

// 拡大率が整数でない場合も、一覧の行の境目からウィンドウの背後が透けない
fn fractional_scale(window: &Rc<Window>, folder: &Path) {
    let sides = ["scale-l", "scale-r"].map(|name| folder.join(name));
    for (side, text) in sides.iter().zip(["l", "r"]) {
        fs::create_dir_all(side).unwrap();
        for i in 0..40 {
            fs::write(side.join(format!("{i}")), text).unwrap();
        }
    }
    // 列が狭い場合は、修正前でも透けない
    let size = window.window.default_size();
    window.window.set_default_size(1200, 800);
    wait("大きさの変更", || window.window.width() > 1100);
    let doc = open(window, &[&sides[0], &sides[1]]);
    let paintable = gtk::WidgetPaintable::new(Some(&window.window));
    let snapshot = gtk::Snapshot::new();
    snapshot.scale(1.2, 1.2);
    let (width, height) = (paintable.intrinsic_width(), paintable.intrinsic_height());
    paintable.snapshot(&snapshot, width.into(), height.into());
    // GPU がない環境では GTK が Cairo を選択し、この問題が発生しないため、明示する
    let renderer = gtk::gsk::GLRenderer::new();
    renderer.realize_for_display(&doc.root().display()).unwrap();
    let texture = renderer.render_texture(snapshot.to_node().unwrap(), None);
    let stride = texture.width() as usize * 4;
    let mut data = vec![0; stride * texture.height() as usize];
    texture.download(&mut data, stride);
    renderer.unrealize();
    // ウィンドウの外周には、影と丸い角がある
    let margin = 40;
    let rows = data.chunks(stride).enumerate();
    for (y, row) in rows
        .skip(margin)
        .take(texture.height() as usize - 2 * margin)
    {
        let inner = &row[margin * 4..stride - margin * 4];
        assert!(inner.chunks(4).all(|pixel| pixel[3] >= 250), "y = {y}");
    }
    doc.request_close();
    window.window.set_default_size(size.0, size.1);
}

// 改行の種類によらず、最終行の削除と同時に直前の改行も削除される
fn last_line_deletion(window: &Rc<Window>, folder: &Path) {
    for (text, expected) in [
        ("ree\r\neee", "ree"),
        ("ree\neee", "ree"),
        ("ree\reee", "ree"),
        ("ree\r\neee\nqqq", "ree\r\neee"),
    ] {
        let paths = [folder.join("long"), folder.join("short")];
        fs::write(&paths[0], text).unwrap();
        fs::write(&paths[1], expected).unwrap();
        let doc = open(window, &[&paths[0], &paths[1]]);
        let view = editor(&doc.root(), 0).unwrap();
        view.grab_focus();
        wait_idle(&doc);
        run(&doc, "next-change");
        wait_idle(&doc);
        run(&doc, "file-delete");
        let buffer = view.buffer();
        let found = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert_eq!(found, expected, "{text:?}");
        run(&doc, "undo");
        doc.request_close();
    }
}

fn font_zoom(window: &Rc<Window>, folder: &Path) {
    let path = folder.join("zoom");
    fs::write(&path, "a\n").unwrap();
    let doc = open(window, &[&path, &path]);
    let view = editor(&doc.root(), 0).unwrap();
    let size = || {
        wait_idle(&doc);
        view.pango_context().font_description().unwrap().size()
    };
    let original = size();
    run(&doc, "zoom-in");
    run(&doc, "zoom-in");
    let larger = size();
    assert!(larger > original);
    run(&doc, "zoom-out");
    assert!((original..larger).contains(&size()));
    run(&doc, "zoom-reset");
    assert_eq!(size(), original);
    doc.request_close();
}

// 異なる種類の画面で使用する操作を除き、キーの割り当ては重複しない
fn accelerators() {
    let shared = ["<Alt>Left", "<Alt>Right", "F9"].map(|key| gtk::accelerator_parse(key).unwrap());
    let mut known = Vec::new();
    for key in ACCELERATORS.iter().flat_map(|(_, keys)| *keys) {
        let parsed = gtk::accelerator_parse(*key).unwrap();
        assert!(
            shared.contains(&parsed) || !known.contains(&parsed),
            "{key}"
        );
        known.push(parsed);
    }
}

fn folder_comparison(window: &Rc<Window>, folder: &Path) {
    let (left, right) = (folder.join("l"), folder.join("r"));
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("sub/only.txt"), "only\n").unwrap();
    fs::write(left.join("both.txt"), "left\n").unwrap();
    fs::write(right.join("both.txt"), "right side\n").unwrap();
    let doc = open(window, &[&left, &right]);
    let views = descendants::<gtk::TreeView>(&doc.root());

    select(&views[0], "sub");
    wait_idle(&doc);
    run(&doc, "folder-copy-right");
    wait("フォルダの複製", || {
        right.join("sub/only.txt").exists()
    });
    wait_idle(&doc);
    select(&views[0], "both.txt");
    wait_idle(&doc);
    run(&doc, "folder-copy-right");
    wait("ファイルの上書き", || {
        fs::read(right.join("both.txt")).unwrap() == b"left\n"
    });
    wait_idle(&doc);
    // 既存のフォルダに複製する場合は確認を表示する
    fs::write(right.join("sub/only.txt"), "changed\n").unwrap();
    select(&views[0], "sub");
    wait_idle(&doc);
    run(&doc, "folder-copy-right");
    click(&dialog(window), "_Replace");
    wait("フォルダの上書き", || {
        fs::read(right.join("sub/only.txt")).unwrap() == b"only\n"
    });
    wait_idle(&doc);
    doc.request_close();
}

// 右のペインで更新した後も、右で選択した行だけを操作の対象とする
fn refresh_in_right_pane(window: &Rc<Window>, folder: &Path) {
    let (left, right) = (folder.join("refresh-l"), folder.join("refresh-r"));
    for side in [&left, &right] {
        fs::create_dir_all(side).unwrap();
        fs::write(side.join("same"), "").unwrap();
    }
    let doc = open(window, &[&left, &right]);
    let views = descendants::<gtk::TreeView>(&doc.root());
    select(&views[1], "same");
    wait_idle(&doc);
    run(&doc, "refresh");
    wait_idle(&doc);
    assert!(views[1].is_focus());
    select(&views[1], "same");
    wait_idle(&doc);
    run(&doc, "folder-delete");
    wait("削除", || !right.join("same").exists());
    assert!(left.join("same").exists());
    wait_idle(&doc);
    doc.request_close();
}

fn folder_filters(window: &Rc<Window>, folder: &Path) {
    let (left, right) = (folder.join("filter-l"), folder.join("filter-r"));
    fs::create_dir_all(left.join("only")).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("only/x"), "x").unwrap();
    for (path, text) in [("Name", "new"), ("name", "old")] {
        let side = if path == "Name" { &left } else { &right };
        fs::write(side.join(path), text).unwrap();
    }
    let doc = open(window, &[&left, &right]);
    let views = descendants::<gtk::TreeView>(&doc.root());
    let toggle = |name: &str| {
        doc.base().actions.activate_action(name, None);
        wait_idle(&doc);
    };
    let rows = || {
        let mut names = Vec::new();
        let column = views[0].column(0).unwrap();
        let model = views[0].model().unwrap();
        model.foreach(|model, _, iter| {
            column.cell_set_cell_data(model, iter, false, false);
            let cells = column.cells().into_iter();
            names.extend(
                cells
                    .filter_map(|cell| cell.downcast::<gtk::CellRendererText>().ok()?.text())
                    .map(String::from),
            );
            false
        });
        names
    };
    assert!(rows().contains(&"only".into()), "{:?}", rows());

    // 「新規」を表示しない場合は、片側にしかないフォルダも表示せず、選択を次回に引き継ぐ
    toggle("folder-status-new");
    assert!(!rows().contains(&"only".into()), "{:?}", rows());
    let saved = settings::settings().strv("folder-status-filters");
    assert!(!saved.iter().any(|name| name == "new"), "{saved:?}");
    toggle("folder-status-new");
    let saved = settings::settings().strv("folder-status-filters");
    assert!(saved.iter().any(|name| name == "new"), "{saved:?}");

    // 名前の大文字と小文字だけが異なるファイルは、上書きせずに元の名前で複製する
    toggle("folder-ignore-case");
    select(&views[0], "Name");
    wait_idle(&doc);
    run(&doc, "folder-copy-right");
    wait("複製", || right.join("Name").exists());
    assert_eq!(fs::read(right.join("name")).unwrap(), b"old");
    wait_idle(&doc);
    toggle("folder-ignore-case");

    doc.request_close();
}

fn version_control(window: &Rc<Window>, folder: &Path) {
    if Command::new("git").arg("--version").output().is_err() {
        eprintln!("git がインストールされていないため省略する");
        return;
    }
    let repo = folder.join("repo");
    fs::create_dir(&repo).unwrap();
    sh(
        &repo,
        "git init -q -b main . && git config user.name t && git config user.email t@example.com",
    );
    fs::write(repo.join("f.txt"), "a\nb\nc\n").unwrap();
    sh(
        &repo,
        "git add -A; git commit -qm base; git checkout -qb other",
    );
    fs::write(repo.join("f.txt"), "a\nremote\nc\n").unwrap();
    sh(&repo, "git commit -qam other; git checkout -q main");
    fs::write(repo.join("f.txt"), "a\nlocal\nc\n").unwrap();
    fs::write(repo.join("new.txt"), "new\n").unwrap();
    sh(&repo, "git commit -qam main");

    let doc = open(window, &[&repo]);
    let view = descendants::<gtk::TreeView>(&doc.root()).remove(0);
    doc.base()
        .actions
        .change_action_state("vc-status-unknown", &true.to_variant());
    wait_idle(&doc);
    select(&view, "new.txt");
    run(&doc, "vc-add");
    wait_idle(&doc);
    assert_eq!(sh(&repo, "git status --short"), "A  new.txt\n");
    select(&view, "new.txt");
    run(&doc, "vc-commit");
    let commit = dialog(window);
    let message = descendants::<sourceview5::View>(&commit).remove(0);
    message.buffer().set_text("メッセージ\n\n本文");
    click(&commit, "Co_mmit");
    wait_idle(&doc);
    assert_eq!(
        sh(&repo, "git log -1 --format=%B"),
        "メッセージ\n\n本文\n\n"
    );
    assert_eq!(sh(&repo, "git status --short"), "");

    // 状態の選択を次回に引き継ぐ
    let saved = settings::settings().strv("vc-status-filters");
    assert!(saved.iter().any(|name| name == "unknown"), "{saved:?}");

    // ファイルの削除後も、他のフォルダの展開状態を維持する
    for name in ["a/x", "b/y", "b/z"] {
        fs::create_dir_all(repo.join(name).parent().unwrap()).unwrap();
        fs::write(repo.join(name), "").unwrap();
    }
    doc.base()
        .actions
        .change_action_state("vc-flatten", &false.to_variant());
    wait_idle(&doc);
    let folder_row = gtk::TreePath::from_string("0:0").unwrap();
    select(&view, "z");
    view.collapse_row(&folder_row);
    wait_idle(&doc);
    run(&doc, "vc-delete-locally");
    wait("削除", || !repo.join("b/z").exists());
    wait_idle(&doc);
    assert!(!view.row_expanded(&folder_row));
    fs::remove_dir_all(repo.join("a")).unwrap();
    fs::remove_dir_all(repo.join("b")).unwrap();
    doc.base()
        .actions
        .change_action_state("vc-flatten", &true.to_variant());
    wait_idle(&doc);

    // 競合を編集して保存し、タブを閉じるときに解決済みとする
    sh(&repo, "git merge other");
    run(&doc, "refresh");
    wait_idle(&doc);
    select(&view, "f.txt");
    run(&doc, "compare");
    wait_idle(&doc);
    let tabs = descendants::<adw::TabView>(&window.window).remove(0);
    wait("比較のタブ", || {
        tabs.selected_page()
            .is_some_and(|page| page.child() != doc.root())
    });
    let merge = tabs.selected_page().unwrap();
    assert!(merge.title().starts_with("f.txt"), "{}", merge.title());
    wait("読み込み", || editor(&merge.child(), 1).is_some());
    let buffer = editor(&merge.child(), 1).unwrap().buffer();
    let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
    assert_eq!(text, "a\n==== BASE ====\nb\n==== BASE ====\nc");
    buffer.set_text("a\nresolved\nc");
    WidgetExt::activate_action(&merge.child(), "view.save-all", None).unwrap();
    wait("保存", || {
        fs::read(repo.join("f.txt")).unwrap() == b"a\nresolved\nc\n"
    });
    wait_idle(&doc);
    tabs.close_page(&merge);
    click(&dialog(window), "Mark _Resolved");
    wait("解決の記録", || {
        sh(&repo, "git status --short") == "M  f.txt\n"
    });
    wait_idle(&doc);
    doc.request_close();
}

fn archive_comparison(window: &Rc<Window>, folder: &Path) {
    if Command::new("bsdtar").arg("--version").output().is_err() {
        eprintln!("bsdtar がインストールされていないため省略する");
        return;
    }
    let [left, right] = ["left.tar.gz", "right.zip"].map(|name| {
        let source = folder.join(format!("source-{name}"));
        fs::create_dir(&source).unwrap();
        fs::write(source.join("f.txt"), name).unwrap();
        let archive = folder.join(name);
        let create = Command::new("bsdtar")
            .args(["-c", "-a", "-f"])
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("f.txt")
            .status();
        assert!(create.unwrap().success());
        archive
    });
    let doc = open(window, &[&left, &right]);
    let (_, folders) = doc.comparison().unwrap();
    // 展開先ではなく、アーカイブの名前を表示する
    assert_eq!(*doc.base().title.borrow(), "left.tar.gz : right.zip");
    let views = descendants::<gtk::TreeView>(&doc.root());
    select(&views[0], "f.txt");
    wait_idle(&doc);
    run(&doc, "folder-compare");
    let tabs = descendants::<adw::TabView>(&window.window).remove(0);
    let is_text = |page: adw::TabPage| editor(&page.child(), 1).is_some();
    wait("ファイルの比較", || {
        tabs.selected_page().is_some_and(is_text)
    });
    let page = tabs.selected_page().unwrap();
    let view = editor(&page.child(), 0).unwrap();
    let buffer = view.buffer();
    let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
    assert_eq!(text, "left.tar.gz");
    // 展開したファイルは終了時に削除されるため、編集できない
    assert!(!view.is_editable());
    tabs.close_page(&page);
    doc.request_close();
    archive::remove_extracted();
    assert!(
        folders
            .iter()
            .all(|folder| !folder.query_exists(gio::Cancellable::NONE))
    );
}

fn image_comparison(window: &Rc<Window>, folder: &Path) {
    let image = gtk::gdk_pixbuf::Pixbuf::new(gtk::gdk_pixbuf::Colorspace::Rgb, false, 8, 4, 4);
    let path = folder.join("image.png");
    image.unwrap().savev(&path, "png", &[]).unwrap();
    let doc = open(window, &[&path, &path]);
    let pictures = descendants::<gtk::Picture>(&doc.root());
    assert_eq!(
        pictures
            .iter()
            .filter(|picture| picture.paintable().is_some())
            .count(),
        2
    );
    doc.request_close();
}

// 最近の比較は専用の履歴に保存し、元の Meld と共有しない
fn recent_comparisons(window: &Rc<Window>) {
    // 一時フォルダのファイルは履歴の対象とならないため、存在しないファイルを使用する
    let files =
        |name: &str| ["l", "r"].map(|side| gio::File::for_path(format!("/none/{side}/{name}")));
    for name in ["first", "second", "first"] {
        recent::add(RecentType::File, &files(name));
    }
    let data = glib::user_data_dir();
    let saved = fs::read_dir(data.join("meld-rs")).unwrap();
    let is_comparison = |entry: &fs::DirEntry| {
        entry
            .path()
            .extension()
            .is_some_and(|name| name == "meldcmp")
    };
    let saved: Vec<_> = saved.flatten().filter(is_comparison).collect();
    assert_eq!(saved.len(), 2);
    // ファイル名の長さと書式は、元の Meld と同じになる
    let mut contents: Vec<_> = saved
        .iter()
        .map(|entry| fs::read_to_string(entry.path()).unwrap())
        .collect();
    contents.sort();
    assert_eq!(
        contents[0],
        "[Comparison]\ntype = File\nuris = file:///none/l/first;file:///none/r/first\n\n"
    );
    assert!(
        saved
            .iter()
            .all(|entry| entry.file_name().len() == "recent-04fby6a7.meldcmp".len())
    );
    assert!(data.join("meld-rs/recent.xbel").exists());
    assert!(!data.join("meld").exists() && !data.join("recently-used.xbel").exists());

    let popover = gtk::Popover::new();
    popover.set_parent(&window.window);
    recent::setup_selector(&popover, |_| ());
    // ウィンドウの表示前にポップオーバーを開くと、weston が異常終了する
    wait("ウィンドウの表示", || window.window.width() > 0);
    popover.popup();
    let count = || descendants::<gtk::ListBoxRow>(&popover).len();
    wait("最近の比較の表示", || count() == 2);
    popover.unparent();
}

fn preferences_dialog(window: &Rc<Window>) {
    let settings = settings::settings();
    let dialog = preferences::dialog();
    dialog.present(Some(&window.window));
    // タブの文字は省略されない
    let tabs = || {
        let mut labels = descendants::<gtk::Label>(&dialog);
        labels.retain(|label| {
            label.is_mapped() && label.width() > 0 && label.text() == "Folder Comparison"
        });
        labels
    };
    wait("タブの表示", || !tabs().is_empty());
    assert!(tabs().iter().all(|label| !label.layout().is_ellipsized()));
    let rows = descendants::<adw::ComboRow>(&dialog);
    let row = |id: &str| {
        rows.iter()
            .find(|row| row.buildable_id().is_some_and(|name| name == id))
    };
    if let Some(row) = row("text_wrapping_combo_row") {
        row.set_selected(1);
        assert_eq!(settings.string("wrap-mode"), "word");
    }
    let count = || settings.value("text-filters").n_children();
    let before = count();
    let list = preferences::filter_list("text-filters", FilterType::Regex);
    let buttons = descendants::<gtk::Button>(&list);
    let button = |id: &str| {
        buttons
            .iter()
            .find(|b| b.buildable_id().is_some_and(|name| name == id))
            .unwrap()
    };
    button("add").emit_clicked();
    assert_eq!(count(), before + 1);
    let view = descendants::<gtk::TreeView>(&list).remove(0);
    let path = gtk::TreePath::from_indices(&[before as i32]);
    view.selection().select_path(&path);
    assert!(!button("move_down").is_sensitive());
    button("move_up").emit_clicked();
    let label = |index: usize| {
        settings
            .value("text-filters")
            .child_value(index)
            .child_value(0)
    };
    assert_eq!(label(before - 1).str(), Some("label"));
    button("remove").emit_clicked();
    assert_eq!(count(), before);
    assert_ne!(label(before - 1).str(), Some("label"));
    dialog.force_close();
    settings.reset("wrap-mode");
}

#[test]
fn gui() {
    let folder = std::env::temp_dir().join(format!("meld-gui-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    // SAFETY: 他のスレッドが環境変数を参照する前に設定する。利用者の設定とデータは変更しない
    unsafe {
        std::env::set_var("GSETTINGS_BACKEND", "memory");
        std::env::set_var("LANGUAGE", "C");
        // git から起動した場合に設定される。config::init により除去される
        std::env::set_var("GIT_DIR", "/nonexistent");
        for name in ["XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME"] {
            std::env::set_var(name, folder.join(name));
        }
    }
    config::init().unwrap();
    adw::init().unwrap();
    sourceview5::init();
    settings::init();
    let display = gtk::gdk::Display::default().unwrap();
    println!("backend: {}", display.type_());
    style::init_font_css(&display);
    let flags = gio::ApplicationFlags::NON_UNIQUE;
    // style.css も本体と同じように読み込む
    let app = adw::Application::builder()
        .application_id("io.github.shelaf.MeldRs.Test")
        .flags(flags)
        .resource_base_path(config::RESOURCE_BASE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    widgets::init();
    let window = Window::new(&app);
    window.window.set_default_size(1000, 700);
    window.window.present();
    let tests: [(&str, fn(&Rc<Window>, &Path)); 20] = [
        ("buffer", |_, _| {
            buffer_lines();
            empty_buffer();
            buffer_newlines();
            buffer_filters();
            theme_colors();
            accelerators();
        }),
        ("file", file_comparison),
        ("unsaved", unsaved_changes),
        ("slow", slow_comparison),
        ("syntax", syntax_highlighting),
        ("swap", swap_with_empty_pane),
        ("missing", missing_file),
        ("busy", loading_while_measuring),
        ("indicator", busy_indicator),
        ("scale", fractional_scale),
        ("delete", last_line_deletion),
        ("zoom", font_zoom),
        ("folder", folder_comparison),
        ("refresh", refresh_in_right_pane),
        ("filter", folder_filters),
        ("vc", version_control),
        ("archive", archive_comparison),
        ("image", image_comparison),
        ("recent", |window, _| recent_comparisons(window)),
        ("preferences", |window, _| preferences_dialog(window)),
    ];
    // 別々のプロセスで並列に実行できるように、環境変数で項目を選択する
    let only = std::env::var("MELD_GUI_TEST").ok();
    for (name, test) in tests {
        if only.as_ref().is_none_or(|only| only == name) {
            test(&window, &folder);
            println!("{name}: ok");
        }
    }
    fs::remove_dir_all(&folder).unwrap();
}
