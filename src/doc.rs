// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2006 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2011-2021 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2012-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/melddoc.py と meld/task.py を Rust へ移植したもの

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;

use futures_util::future::{AbortHandle, abortable};
use gtk::{gdk, gio, glib, prelude::*};

use crate::recent::RecentType;
use crate::vcview::VcView;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Normal,
    Closing,
    SavingError,
}

/// バージョン管理画面から開いたファイル比較の追加情報
#[derive(Clone, Default)]
pub struct Meta {
    /// タブを閉じた後も、競合の解決を記録できるように保持する
    pub parent: Option<Rc<VcView>>,
    pub prompt_resolve: bool,
    pub labels: Vec<Option<String>>,
    pub tab_label: Option<String>,
}

#[derive(Clone, Default)]
pub struct DiffOptions {
    pub auto_compare: bool,
    pub auto_merge: bool,
    pub merge_output: Option<gio::File>,
    pub meta: Option<Meta>,
}

pub enum Event {
    /// タブを閉じてよい状態になった
    Closed,
    CreateDiff(Vec<Option<gio::File>>, DiffOptions),
    /// 新規比較タブで選択された比較を開き、そのタブを閉じる
    Open(RecentType, Vec<Option<gio::File>>),
    FileChanged(PathBuf),
    /// 引数は変更前の状態
    StateChanged(State),
    TitleChanged,
    /// 実行中の処理の有無または進捗が変化した
    Busy,
}

type EventHandler = Rc<dyn Fn(Event)>;
type Task = Pin<Box<dyn Future<Output = ()>>>;

/// タブ内の画面に共通する状態
pub struct Base {
    pub actions: gio::SimpleActionGroup,
    pub title: RefCell<String>,
    /// Pango マークアップ
    pub tooltip: RefCell<String>,
    pub state: Cell<State>,
    handler: RefCell<Option<EventHandler>>,
    tasks: RefCell<VecDeque<Task>>,
    runner: RefCell<Option<glib::JoinHandle<()>>>,
    current: RefCell<Option<AbortHandle>>,
    jobs: RefCell<Vec<gio::Cancellable>>,
    pub progress: RefCell<String>,
    handlers: RefCell<Vec<(glib::Object, glib::SignalHandlerId)>>,
}

impl Default for Base {
    fn default() -> Self {
        Self {
            actions: gio::SimpleActionGroup::new(),
            title: RefCell::default(),
            tooltip: RefCell::default(),
            state: Cell::default(),
            handler: RefCell::default(),
            tasks: RefCell::default(),
            runner: RefCell::default(),
            current: RefCell::default(),
            jobs: RefCell::default(),
            progress: RefCell::default(),
            handlers: RefCell::default(),
        }
    }
}

impl Base {
    pub fn connect(&self, handler: impl Fn(Event) + 'static) {
        self.handler.replace(Some(Rc::new(handler)));
    }

    pub fn emit(&self, event: Event) {
        let handler = self.handler.borrow().clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    pub fn set_state(&self, state: State) {
        let old = self.state.replace(state);
        if old != state {
            self.emit(Event::StateChanged(old));
        }
    }

    pub fn set_title(&self, title: String, tooltip: &[String]) {
        self.title.replace(title);
        self.tooltip.replace(crate::dialogs::markup_lines(tooltip));
        self.emit(Event::TitleChanged);
    }

    fn action(&self, name: &str) -> Option<gio::SimpleAction> {
        self.actions.lookup_action(name).and_downcast()
    }

    pub fn enable(&self, name: &str, enabled: bool) {
        if let Some(action) = self.action(name) {
            action.set_enabled(enabled);
        }
    }

    pub fn action_state(&self, name: &str) -> bool {
        self.action(name)
            .and_then(|action| action.state()?.get())
            .unwrap_or_default()
    }

    pub fn add_action(&self, name: &str, run: impl Fn() + 'static) {
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| run());
        self.actions.add_action(&action);
    }

    /// 真偽値を持つ操作を追加する。run は変更後の値を受け取る
    pub fn add_toggle(&self, name: &str, state: bool, run: impl Fn(bool) + 'static) {
        let action = gio::SimpleAction::new_stateful(name, None, &state.to_variant());
        action.connect_change_state(move |action, value| {
            let Some(value) = value.and_then(|value| value.get::<bool>()) else {
                return;
            };
            action.set_state(&value.to_variant());
            run(value);
        });
        self.actions.add_action(&action);
    }

    /// タブを閉じるまで有効なシグナルハンドラを登録する
    pub fn keep_handler(&self, object: &impl IsA<glib::Object>, handler: glib::SignalHandlerId) {
        self.handlers
            .borrow_mut()
            .push((object.clone().upcast(), handler));
    }

    /// add_toggle の処理を実行せずに、表示だけを変更する
    pub fn set_toggle(&self, name: &str, state: bool) {
        if let Some(action) = self.action(name) {
            action.set_state(&state.to_variant());
        }
    }

    pub fn close(&self) {
        for (object, handler) in self.handlers.take() {
            object.disconnect(handler);
        }
        self.set_state(State::Closing);
        self.stop();
        self.emit(Event::Closed);
    }
}

/// 時間のかかる処理を、画面の更新を妨げずに順番に実行する
impl Base {
    pub fn is_busy(&self) -> bool {
        self.runner.borrow().is_some() || !self.jobs.borrow().is_empty()
    }

    /// 順番を待たずに別スレッドで実行する処理を登録する。完了時に finish_job を呼び出す
    pub fn start_job(&self) -> gio::Cancellable {
        let job = gio::Cancellable::new();
        self.jobs.borrow_mut().push(job.clone());
        self.emit(Event::Busy);
        job
    }

    pub fn finish_job(&self, job: &gio::Cancellable) {
        self.jobs.borrow_mut().retain(|other| other != job);
        self.emit(Event::Busy);
    }

    /// 実行中の処理だけを中止し、待機中の処理へ進む
    pub fn stop_current(&self) {
        if let Some(task) = self.current.take() {
            task.abort();
            return;
        }
        for job in self.jobs.take() {
            job.cancel();
        }
        self.emit(Event::Busy);
    }

    pub fn stop(&self) {
        self.current.take();
        self.tasks.borrow_mut().clear();
        if let Some(runner) = self.runner.take() {
            runner.abort();
        }
        for job in self.jobs.take() {
            job.cancel();
        }
        self.progress.take();
        self.emit(Event::Busy);
    }

    pub fn set_progress(&self, text: String) {
        self.progress.replace(text);
        self.emit(Event::Busy);
    }
}

/// 描画の直後の優先度。DEFAULT_IDLE では、GtkTreeView がすべての行の高さを計測し終えるまで
/// 実行されないため、行が多いフォルダ比較の後に開いたファイルが空のまま表示される
pub fn task_priority() -> glib::Priority {
    glib::Priority::from(gdk::PRIORITY_REDRAW as i32 + 1)
}

/// 処理を末尾に追加する。base はタスクが保持する画面から取り出す
pub fn add_task<D: Doc + 'static>(doc: &Rc<D>, task: impl Future<Output = ()> + 'static) {
    let base = doc.base();
    base.tasks.borrow_mut().push_back(Box::pin(task));
    if base.runner.borrow().is_some() {
        return;
    }
    let weak = Rc::downgrade(doc);
    let runner =
        glib::MainContext::default().spawn_local_with_priority(task_priority(), async move {
            loop {
                let task = weak
                    .upgrade()
                    .and_then(|doc| doc.base().tasks.borrow_mut().pop_front());
                let Some(task) = task else { break };
                let (task, handle) = abortable(task);
                if let Some(doc) = weak.upgrade() {
                    doc.base().current.replace(Some(handle));
                }
                let _ = task.await;
            }
            if let Some(doc) = weak.upgrade() {
                doc.base().runner.take();
                doc.base().current.take();
                doc.base().progress.take();
                doc.base().emit(Event::Busy);
            }
        });
    base.runner.replace(Some(runner));
    base.emit(Event::Busy);
}

/// 入力や描画の処理を優先し、それらが済んだ後に再開する
pub async fn yield_now() {
    let _ = glib::MainContext::default()
        .spawn_local_with_priority(task_priority(), async {})
        .await;
}

/// ヘッダーバーのうち、画面の種類に応じて表示する部分
#[derive(Clone, Copy, Default)]
pub struct Visibility {
    pub text: bool,
    pub folder: bool,
    pub vc: bool,
    pub conflicts: bool,
}

pub trait Doc: Any {
    fn base(&self) -> &Base;
    fn root(&self) -> gtk::Widget;

    fn visibility(&self) -> Visibility {
        Visibility::default()
    }

    fn toolbar(&self) -> Option<gtk::Widget> {
        None
    }

    /// 最近の比較に記録する内容。空のペインがある場合は None
    fn comparison(&self) -> Option<(RecentType, Vec<gio::File>)> {
        None
    }

    fn set_labels(&self, _labels: &[String]) {}

    fn on_file_changed(&self, _path: &Path) {}

    /// 他のタブからこのタブへ切り替わった
    fn on_selected(&self) {}

    /// 利用者による処理の停止
    fn stop(&self) {
        self.base().stop_current();
    }

    fn request_close(&self) {
        self.base().close();
    }
}
