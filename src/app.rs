// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/meldapp.py と meld/accelerators.py を Rust へ移植したもの

use std::cell::{Cell, RefCell};
use std::ffi::{c_int, c_uint, c_ulong};
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gdk, gio, glib};

use crate::archive;
use crate::cli::{self, Options, Request};
use crate::config::{APPLICATION_ID, RESOURCE_BASE};
use crate::doc::DiffOptions;
use crate::files;
use crate::preferences;
use crate::settings;
use crate::style;
use crate::vc;
use crate::widgets;
use crate::window::Window;

/// 対処できない GTK などの警告は表示しない
const SILENCED_MESSAGES: [&str; 3] = [
    "Drawing a gadget with negative dimensions",
    "resource overlay",
    "Vulkan: Loader Message:",
];
/// コマンドラインの指定に誤りがある場合の終了コード
const USAGE_ERROR: u8 = 2;
const SIGINT: c_int = 2;

pub const ACCELERATORS: [(&str, &[&str]); 46] = [
    ("app.quit", &["<Primary>Q"]),
    ("app.help", &["F1"]),
    ("app.preferences", &["<Primary>comma"]),
    ("view.find", &["<Primary>F"]),
    ("view.find-next", &["<Primary>G", "F3"]),
    ("view.find-previous", &["<Primary><Shift>G", "<Shift>F3"]),
    ("view.find-replace", &["<Primary>H"]),
    ("view.go-to-line", &["<Primary>I"]),
    // next-change は移動先がないと無効になり警告音が鳴らないため、常に有効な操作を割り当てる
    (
        "view.next-change-shortcut",
        &["<Alt>Down", "<Alt>KP_Down", "<Primary>D"],
    ),
    (
        "view.previous-change-shortcut",
        &["<Alt>Up", "<Alt>KP_Up", "<Primary>E"],
    ),
    ("view.next-pane", &["<Alt>Page_Down"]),
    ("view.previous-pane", &["<Alt>Page_Up"]),
    ("view.open-external", &["<Primary><Shift>O"]),
    ("view.undo", &["<Primary>Z"]),
    ("view.redo", &["<Primary><Shift>Z"]),
    ("view.refresh", &["<Control>R", "F5"]),
    ("view.save", &["<Primary>S"]),
    ("view.save-all", &["<Primary><Shift>L"]),
    ("view.save-as", &["<Primary><Shift>S"]),
    ("win.close", &["<Primary>W"]),
    ("win.gear-menu", &["F10"]),
    ("win.fullscreen", &["F11"]),
    ("win.new-tab", &["<Primary>N"]),
    ("win.stop", &["Escape"]),
    ("view.file-previous-conflict", &["<Primary>J"]),
    ("view.file-next-conflict", &["<Primary>K"]),
    ("view.file-push-left", &["<Alt>Left"]),
    ("view.file-push-right", &["<Alt>Right"]),
    ("view.file-pull-left", &["<Alt><Shift>Right"]),
    ("view.file-pull-right", &["<Alt><Shift>Left"]),
    ("view.file-copy-left-up", &["<Alt>bracketleft"]),
    ("view.file-copy-right-up", &["<Alt>bracketright"]),
    ("view.file-copy-left-down", &["<Alt>semicolon"]),
    ("view.file-copy-right-down", &["<Alt>quoteright"]),
    ("view.file-delete", &["<Alt>Delete", "<Alt>KP_Delete"]),
    ("view.show-overview-map", &["F9"]),
    (
        "view.zoom-in",
        &["<Primary>plus", "<Primary>equal", "<Primary>KP_Add"],
    ),
    ("view.zoom-out", &["<Primary>minus", "<Primary>KP_Subtract"]),
    ("view.zoom-reset", &["<Primary>0", "<Primary>KP_0"]),
    ("view.swap-2-panes", &["<Alt>backslash"]),
    ("view.folder-compare", &["Return"]),
    ("view.folder-copy-left", &["<Alt>Left"]),
    ("view.folder-copy-right", &["<Alt>Right"]),
    ("view.folder-delete", &["Delete"]),
    ("view.vc-commit", &["<Primary>M"]),
    ("view.vc-console-visible", &["F9"]),
];

pub struct App {
    app: adw::Application,
    windows: RefCell<Vec<Rc<Window>>>,
    exit_code: Cell<u8>,
}

// Rust のバインディングに含まれない関数を補う
unsafe extern "C" {
    fn g_unix_signal_add(
        signum: c_int,
        handler: glib::ffi::GSourceFunc,
        data: glib::ffi::gpointer,
    ) -> c_uint;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
}

/// 端末の列数。端末ではない場合は80
fn terminal_width() -> usize {
    const TIOCGWINSZ: c_ulong = 0x5413;
    let columns = std::env::var("COLUMNS").ok();
    if let Some(columns) = columns.and_then(|c| c.parse().ok()).filter(|&c| c > 2) {
        return columns;
    }
    // 行数、列数、幅と高さのピクセル数
    let mut size = [0u16; 4];
    // SAFETY: size は、TIOCGWINSZ が書き込む winsize 構造体と同じ大きさである
    let result = unsafe { ioctl(1, TIOCGWINSZ, size.as_mut_ptr()) };
    if result == 0 && size[1] > 2 {
        size[1].into()
    } else {
        80
    }
}

unsafe extern "C" fn quit(_data: glib::ffi::gpointer) -> glib::ffi::gboolean {
    if let Some(app) = gio::Application::default() {
        app.quit();
    }
    glib::ffi::G_SOURCE_REMOVE
}

pub fn run() -> glib::ExitCode {
    glib::log_set_writer_func(|level, fields| {
        let message = fields.iter().find(|field| field.key() == "MESSAGE");
        let message = message.and_then(|field| field.value_str()).unwrap_or("");
        if SILENCED_MESSAGES.iter().any(|text| message.contains(text)) {
            return glib::LogWriterOutput::Handled;
        }
        glib::log_writer_default(level, fields)
    });
    let app = adw::Application::builder()
        .application_id(APPLICATION_ID)
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .resource_base_path(RESOURCE_BASE)
        .build();
    glib::set_application_name("Meld");
    glib::set_prgname(Some(APPLICATION_ID));

    let this = Rc::new(App {
        app: app.clone(),
        windows: RefCell::default(),
        exit_code: Cell::default(),
    });
    app.connect_startup(glib::clone!(
        #[weak]
        this,
        move |_| this.startup()
    ));
    app.connect_activate(glib::clone!(
        #[weak]
        this,
        move |app| {
            let window = app
                .active_window()
                .unwrap_or_else(|| this.new_window().window.clone().upcast());
            window.present();
        }
    ));
    app.connect_command_line(glib::clone!(
        #[weak]
        this,
        #[upgrade_or]
        glib::ExitCode::FAILURE,
        move |_, command_line| this.on_command_line(command_line)
    ));
    // 展開したアーカイブなどを削除してから終了する
    // SAFETY: quit は、GTK を使用するこのスレッドのメインループから呼び出される
    unsafe { g_unix_signal_add(SIGINT, Some(quit), std::ptr::null_mut()) };
    let status = app.run();
    vc::remove_temporary_files();
    archive::remove_extracted();
    match this.exit_code.get() {
        0 => status,
        code => glib::ExitCode::from(code),
    }
}

impl App {
    fn startup(self: &Rc<Self>) {
        gtk::Window::set_default_icon_name(APPLICATION_ID);
        sourceview5::init();
        widgets::init();
        settings::init();
        if let Some(display) = gdk::Display::default() {
            style::init_font_css(&display);
        }
        for (action, accelerators) in ACCELERATORS {
            self.app.set_accels_for_action(action, accelerators);
        }

        let app = self;
        let actions: [(&str, fn(&Rc<Self>)); 5] = [
            ("preferences", |app| {
                preferences::dialog().present(app.app.active_window().as_ref());
            }),
            ("help", |app| {
                let window = app.app.active_window();
                glib::spawn_future_local(async move {
                    let launcher = gtk::UriLauncher::new("https://meld.app/help/");
                    if let Err(e) = launcher.launch_future(window.as_ref()).await {
                        glib::g_warning!("meld", "{e}");
                    }
                });
            }),
            ("about", Self::show_about),
            ("shortcuts", |app| {
                let path = format!("{RESOURCE_BASE}/shortcuts-dialog.ui");
                let dialog: adw::ShortcutsDialog = gtk::Builder::from_resource(&path)
                    .object("shortcuts_dialog")
                    .unwrap();
                dialog.present(app.app.active_window().as_ref());
            }),
            ("quit", |app| {
                let windows = app.windows.borrow().clone();
                windows.iter().for_each(|window| window.window.close());
            }),
        ];
        for (name, run) in actions {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[weak]
                app,
                move |_, _| run(&app)
            ));
            self.app.add_action(&action);
        }
    }

    fn show_about(self: &Rc<Self>) {
        // 名称、アイコン、Web サイト、不具合の報告先、ライセンスは metainfo から設定される
        let metainfo = format!("{RESOURCE_BASE}/{APPLICATION_ID}.metainfo.xml");
        let dialog = adw::AboutDialog::from_appdata(&metainfo, None);
        dialog.set_version(env!("CARGO_PKG_VERSION"));
        dialog.set_comments("Rust port of Meld");
        dialog.set_copyright(
            "Copyright © 2002-2009 Stephen Kennedy\nCopyright © 2009-2026 Kai Willadsen",
        );
        dialog.set_developers(&["Kai Willadsen", "Stephen Kennedy", "Vincent Legoll"]);
        dialog.set_artists(&["GNOME Project", "Josef Vybíral"]);
        dialog.set_translator_credits(&gettext("translator-credits"));
        dialog.present(self.app.active_window().as_ref());
    }

    fn new_window(self: &Rc<Self>) -> Rc<Window> {
        let app = self;
        let window = Window::new(&self.app);
        window.window.connect_destroy(glib::clone!(
            #[weak]
            app,
            move |destroyed| {
                app.windows
                    .borrow_mut()
                    .retain(|window| window.window != *destroyed);
            }
        ));
        self.windows.borrow_mut().push(window.clone());
        window
    }

    fn active_window(&self) -> Option<Rc<Window>> {
        let active = self.app.active_window()?;
        let windows = self.windows.borrow();
        windows
            .iter()
            .find(|window| *window.window.upcast_ref::<gtk::Window>() == active)
            .cloned()
    }

    fn on_command_line(
        self: &Rc<Self>,
        command_line: &gio::ApplicationCommandLine,
    ) -> glib::ExitCode {
        let args: Vec<String> = command_line
            .arguments()
            .iter()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        match cli::parse(&args) {
            Ok(Request::Help) => command_line.print_literal(&cli::help(terminal_width() - 2)),
            Ok(Request::Version) => {
                command_line.print_literal(&format!("meld {}\n", env!("CARGO_PKG_VERSION")));
            }
            Ok(Request::Open(options)) => {
                let app = self.clone();
                let command_line = command_line.clone();
                let hold = self.app.hold();
                glib::spawn_future_local(async move {
                    app.open(&command_line, options).await;
                    drop(hold);
                });
            }
            Err(message) => {
                self.fail(command_line, &message);
                return glib::ExitCode::from(USAGE_ERROR);
            }
        }
        glib::ExitCode::SUCCESS
    }

    fn fail(&self, command_line: &gio::ApplicationCommandLine, message: &str) {
        let error = gettext("Error: %s\n").replace("%s", message);
        command_line.printerr_literal(&format!("{}\n{error}", cli::usage()));
        command_line.set_exit_code(glib::ExitCode::from(USAGE_ERROR));
        if !command_line.is_remote() {
            self.exit_code.set(USAGE_ERROR);
        }
    }

    /// 既に起動している場合は、--newtab の指定がない限り新しいウィンドウで開く
    async fn open(self: &Rc<Self>, command_line: &gio::ApplicationCommandLine, options: Options) {
        let saved = options
            .files
            .first()
            .filter(|file| options.files.len() == 1 && file.ends_with(".meldcmp"));
        let saved = options.comparison_file.as_ref().or(saved).cloned();
        let reused = self
            .active_window()
            .filter(|_| !command_line.is_remote() || options.new_tab || saved.is_some());
        let is_reused = reused.is_some() && command_line.is_remote();
        let window = reused.unwrap_or_else(|| self.new_window());
        let mut error = None;
        let mut is_opened = false;
        if let Some(path) = saved {
            match window.open_recent(&command_line.create_file_for_arg(expand_home(&path))) {
                Ok(doc) => self.wait_for(&window, &doc, command_line),
                Err(e) => error = Some(e),
            }
        } else {
            let mut comparisons = options.diffs;
            if !options.files.is_empty() {
                comparisons.insert(0, options.files);
            }
            let only_one = comparisons.len() == 1;
            for (index, paths) in comparisons.into_iter().enumerate() {
                let files: Result<Vec<_>, String> = paths
                    .iter()
                    .map(|path| file_for_arg(command_line, path))
                    .collect();
                let diff_options = DiffOptions {
                    auto_compare: options.auto_compare,
                    auto_merge: options.auto_merge && index == 0,
                    merge_output: options
                        .output
                        .as_ref()
                        .filter(|_| index == 0)
                        .and_then(|path| file_for_arg(command_line, path).ok().flatten()),
                    meta: None,
                };
                let opened = match files {
                    Ok(files)
                        if diff_options.auto_merge
                            && files.iter().flatten().any(files::is_directory) =>
                    {
                        Err(gettext("can’t auto-merge directories"))
                    }
                    Ok(files) => window.open(files, diff_options, index == 0).await,
                    Err(e) => Err(e),
                };
                is_opened |= opened.is_ok();
                match opened {
                    Ok(Some(doc)) if index == 0 => {
                        if !options.labels.is_empty() {
                            doc.set_labels(&options.labels);
                        }
                        if only_one {
                            self.wait_for(&window, &doc, command_line);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => error = Some(e),
                }
            }
        }

        if let Some(error) = error {
            if !is_opened {
                self.fail(command_line, &error);
                // 起動中のウィンドウは変更しない
                if !is_reused {
                    window.window.destroy();
                }
                return;
            }
            command_line.printerr_literal(&format!("{error}\n"));
        }
        if window.is_empty() {
            window.new_tab();
        }
        window.window.present();
    }

    /// 比較のタブを閉じるまで、呼び出し元のコマンドを終了しない
    fn wait_for(
        &self,
        window: &Rc<Window>,
        doc: &Rc<dyn crate::doc::Doc>,
        command_line: &gio::ApplicationCommandLine,
    ) {
        let command_line = command_line.clone();
        window.on_tab_closed(doc, move || command_line.done());
    }
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => glib::home_dir().join(rest),
        None => path.into(),
    }
}

fn file_for_arg(
    command_line: &gio::ApplicationCommandLine,
    arg: &str,
) -> Result<Option<gio::File>, String> {
    let file = command_line.create_file_for_arg(arg);
    if !file.query_exists(gio::Cancellable::NONE) {
        // コロンを含む相対パスは、URI と解釈される
        if let Some(cwd) = command_line.cwd() {
            let relative = gio::File::for_path(cwd).resolve_relative_path(arg);
            if relative.query_exists(gio::Cancellable::NONE) {
                return Ok(Some(relative));
            }
        }
        if arg == "@blank" {
            return Ok(None);
        }
    }
    if files::is_directory(&file) && file.path().is_none() {
        return Err(gettext("remote folder “{}” not supported").replace("{}", arg));
    }
    Ok(Some(file))
}
