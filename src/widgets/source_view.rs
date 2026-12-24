// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2009 Vincent Legoll <vincent.legoll@gmail.com>
// Copyright (C) 2010-2011, 2013-2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/sourceview.py を Rust へ移植したもの

use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk};
use sourceview5 as gsv;
use sourceview5::prelude::*;
use sourceview5::subclass::prelude::*;

use super::{PaneChunks, visible_lines, y_for_line};
use crate::buffer::MeldBuffer;
use crate::config::RESOURCE_BASE;
use crate::settings::{self, meld_settings, settings};
use crate::style;

/// 末尾の行を画面の中央へ寄せるために追加する余白の行数
const OVERSCROLL_LINES: i32 = 5;

/// 編集や移動の直後に対象を示す、徐々に消える強調表示
struct Fade {
    start: gtk::TextMark,
    end: gtk::TextMark,
    color: gdk::RGBA,
    outline: bool,
    started: i64,
    duration: i64,
}

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::MeldSourceView)]
    pub struct MeldSourceView {
        /// GtkSourceView の同名のプロパティは、独自の背景描画で隠れるため使用しない
        #[property(get, set)]
        highlight_current_line_local: Cell<bool>,
        #[property(get, set = Self::set_show_line_numbers, explicit_notify)]
        show_line_numbers: Cell<bool>,
        #[property(get, set)]
        wrap_mode_bool: Cell<bool>,
        #[property(get, set)]
        draw_spaces_bool: Cell<bool>,

        pub chunks: RefCell<Option<PaneChunks>>,
        pub syncpoints: RefCell<Rc<RefCell<Vec<gtk::TextMark>>>>,
        pub line_renderer: OnceCell<gsv::GutterRenderer>,
        pub popup_hook: RefCell<Option<Box<dyn Fn()>>>,
        pub menu: OnceCell<gtk::PopoverMenu>,
        pub(super) fades: RefCell<Vec<Fade>>,
        pub(super) fade_tick: RefCell<Option<gtk::TickCallbackId>>,
        settings_handler: Cell<Option<glib::SignalHandlerId>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for MeldSourceView {
        const NAME: &'static str = "MeldSourceView";
        type Type = super::MeldSourceView;
        type ParentType = gsv::View;

        fn class_init(klass: &mut Self::Class) {
            klass.install_action("menu.popup", None, |view, _, _| {
                let buffer = view.buffer();
                let location = view.iter_location(&buffer.iter_at_mark(&buffer.get_insert()));
                let (x, y) = view.buffer_to_window_coords(
                    gtk::TextWindowType::Widget,
                    location.x(),
                    location.y() + location.height(),
                );
                view.popup_menu(x, y);
            });
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for MeldSourceView {
        fn constructed(&self) {
            self.parent_constructed();
            let view = self.obj();
            view.add_css_class("meld-monospace-font");
            view.set_buffer(Some(&MeldBuffer::default()));

            view.bind_property("wrap-mode-bool", &*view, "wrap-mode")
                .bidirectional()
                .transform_to(|_, wrap: bool| {
                    let mode = match settings().enum_("wrap-mode") {
                        _ if !wrap => gtk::WrapMode::None,
                        1 => gtk::WrapMode::Char,
                        3 => gtk::WrapMode::WordChar,
                        _ => gtk::WrapMode::Word,
                    };
                    Some(mode)
                })
                .transform_from(|_, mode: gtk::WrapMode| Some(mode != gtk::WrapMode::None))
                .build();
            view.bind_property("draw-spaces-bool", &view.space_drawer(), "enable-matrix")
                .sync_create()
                .build();
            settings::bind_view(
                &*view,
                &[
                    ("highlight-current-line", "highlight-current-line-local"),
                    ("indent-width", "tab-width"),
                    (
                        "insert-spaces-instead-of-tabs",
                        "insert-spaces-instead-of-tabs",
                    ),
                    ("enable-space-drawer", "draw-spaces-bool"),
                    ("wrap-mode", "wrap-mode"),
                    ("show-line-numbers", "show-line-numbers"),
                ],
            );

            view.connect_highlight_current_line_local_notify(|view| view.queue_draw());
            view.connect_realize(|view| view.update_overscroll());
            view.apply_style();
            let weak = view.downgrade();
            let handler = meld_settings().connect_changed(move |key| {
                let Some(view) = weak.upgrade() else { return };
                if key == "style-scheme" {
                    view.apply_style();
                    return;
                }
                // CSS は次の描画時に反映されるため、測定をその後まで遅らせる
                glib::idle_add_local_once(glib::clone!(
                    #[weak]
                    view,
                    move || view.update_overscroll()
                ));
            });
            self.settings_handler.set(Some(handler));

            let builder =
                gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filediff-menus.ui"));
            let model: gtk::gio::MenuModel = builder.object("filediff-context-menu").unwrap();
            let menu = gtk::PopoverMenu::from_model(Some(&model));
            menu.set_parent(&*view);
            menu.set_position(gtk::PositionType::Bottom);
            menu.set_has_arrow(false);
            menu.set_halign(gtk::Align::Start);
            self.menu.set(menu).unwrap();

            let click = gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .exclusive(true)
                .propagation_phase(gtk::PropagationPhase::Capture)
                .build();
            click.connect_pressed(glib::clone!(
                #[weak]
                view,
                move |click, _, x, y| {
                    view.grab_focus();
                    view.popup_menu(x as i32, y as i32);
                    click.set_state(gtk::EventSequenceState::Claimed);
                }
            ));
            view.add_controller(click);
        }

        fn dispose(&self) {
            if let Some(handler) = self.settings_handler.take() {
                meld_settings().disconnect(handler);
            }
            if let Some(menu) = self.menu.get() {
                menu.unparent();
            }
        }
    }

    impl WidgetImpl for MeldSourceView {}

    impl TextViewImpl for MeldSourceView {
        fn snapshot_layer(&self, layer: gtk::TextViewLayer, snapshot: gtk::Snapshot) {
            if layer == gtk::TextViewLayer::BelowText {
                self.draw_background(&snapshot);
            }
            self.parent_snapshot_layer(layer, snapshot);
        }

        // 標準の貼り付けは、比較用のタグまで複製するため使用しない
        fn paste_clipboard(&self) {
            let view = self.obj().clone();
            glib::spawn_future_local(async move {
                let Ok(Some(text)) = view.clipboard().read_text_future().await else {
                    return;
                };
                let (buffer, editable) = (view.buffer(), view.is_editable());
                buffer.begin_user_action();
                buffer.delete_selection(true, editable);
                buffer.insert_interactive_at_cursor(&text, editable);
                buffer.end_user_action();
                view.scroll_mark_onscreen(&buffer.get_insert());
            });
        }
    }

    impl ViewImpl for MeldSourceView {}

    impl MeldSourceView {
        fn set_show_line_numbers(&self, show: bool) {
            if self.show_line_numbers.replace(show) == show {
                return;
            }
            if let Some(renderer) = self.line_renderer.get() {
                renderer.set_visible(show);
            }
            self.obj().notify_show_line_numbers();
        }

        fn draw_background(&self, snapshot: &gtk::Snapshot) {
            let view = self.obj();
            let theme = style::theme();
            let visible = view.visible_rect();
            let x = visible.x() as f32;
            let width = view.width() as f32 + 1.0;
            let rect = |y: f32, height: f32| graphene::Rect::new(x, y, width, height);
            let border = |rect: graphene::Rect, widths: [f32; 4], color: gdk::RGBA| {
                snapshot.append_border(
                    &gsk::RoundedRect::from_rect(rect, 0.0),
                    &widths,
                    &[color; 4],
                );
            };

            let lines = visible_lines(&*view);
            if let Some(chunks) = &*self.chunks.borrow() {
                for chunk in chunks.in_lines(lines.clone()) {
                    let top = y_for_line(&*view, chunk.start_a);
                    let height = (y_for_line(&*view, chunk.end_a) - top).max(1) + 1;
                    let area = rect(top as f32, height as f32);
                    let color = theme.change(chunk.tag);
                    if chunk.start_a != chunk.end_a {
                        snapshot.append_color(&color.fill, &area);
                        if chunks.is_current(&chunk) {
                            snapshot.append_color(&theme.current_chunk, &area);
                        }
                    }
                    border(area, [1.0, 0.0, 1.0, 0.0], color.line);
                }
            }

            // 末尾の挿入を示す線と重ならないように2px空ける
            let is_empty = view.buffer().char_count() == 0;
            let end = y_for_line(&*view, if is_empty { 0 } else { usize::MAX }) + 2;
            let margin = visible.y() + visible.height() - end;
            if margin > 0 {
                snapshot.append_color(&theme.overscroll, &rect(end as f32, margin as f32));
            }

            if self.highlight_current_line_local.get() {
                let buffer = view.buffer();
                let (y, height) = view.line_yrange(&buffer.iter_at_mark(&buffer.get_insert()));
                snapshot.append_color(&theme.current_line, &rect(y as f32, height as f32));
            }

            for mark in &*self.syncpoints.borrow().borrow() {
                let line = view.buffer().iter_at_mark(mark).line() as usize;
                if (lines.start..=lines.end).contains(&line) {
                    let y = y_for_line(&*view, line) as f32 - 0.5;
                    border(rect(y, 1.0), [1.0; 4], theme.syncpoint);
                }
            }

            let now = glib::monotonic_time();
            for fade in &*self.fades.borrow() {
                let progress = ((now - fade.started) as f32 / fade.duration as f32).min(1.0);
                let color = fade.color.with_alpha(fade.color.alpha() * (1.0 - progress));
                let y = |mark| view.line_yrange(&view.buffer().iter_at_mark(mark)).0;
                let (mut top, bottom) = (y(&fade.start), y(&fade.end));
                if top == bottom {
                    top -= 1;
                }
                let area = rect(top as f32, (bottom - top + 1) as f32);
                if fade.outline {
                    border(area, [1.0; 4], color);
                } else {
                    snapshot.append_color(&color, &area);
                }
            }
        }
    }
}

glib::wrapper! {
    pub struct MeldSourceView(ObjectSubclass<imp::MeldSourceView>)
        @extends gsv::View, gtk::TextView, gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}

impl MeldSourceView {
    pub fn meld_buffer(&self) -> MeldBuffer {
        self.buffer()
            .downcast()
            .expect("constructed で MeldBuffer を設定済み")
    }

    pub fn set_chunks(&self, chunks: PaneChunks) {
        self.imp().chunks.replace(Some(chunks));
    }

    pub fn set_line_renderer(&self, renderer: gsv::GutterRenderer) {
        renderer.set_visible(self.show_line_numbers());
        let side = match self.direction() {
            gtk::TextDirection::Rtl => gtk::TextWindowType::Right,
            _ => gtk::TextWindowType::Left,
        };
        ViewExt::gutter(self, side).insert(&renderer, -30);
        let _ = self.imp().line_renderer.set(renderer);
    }

    pub fn line_renderer(&self) -> Option<&gsv::GutterRenderer> {
        self.imp().line_renderer.get()
    }

    /// 描画する同期点。追加と削除は共有元で行う
    pub fn set_syncpoints(&self, marks: Rc<RefCell<Vec<gtk::TextMark>>>) {
        self.imp().syncpoints.replace(marks);
    }

    /// 右クリックメニューを表示する直前に実行する処理を登録する
    pub fn connect_popup(&self, hook: impl Fn() + 'static) {
        self.imp().popup_hook.replace(Some(Box::new(hook)));
    }

    fn popup_menu(&self, x: i32, y: i32) {
        let Some(menu) = self.imp().menu.get() else {
            return;
        };
        if let Some(hook) = &*self.imp().popup_hook.borrow() {
            hook();
        }
        menu.set_pointing_to(Some(&gdk::Rectangle::new(x, y, 1, 1)));
        menu.popup();
    }

    fn apply_style(&self) {
        let buffer = self.meld_buffer();
        buffer.set_style_scheme(style::scheme().as_ref());
        let theme = style::theme();
        let tags = buffer.tag_table();
        if let Some(tag) = tags.lookup("inline") {
            tag.set_background_rgba(Some(&theme.inline));
        }
        if let Some(tag) = tags.lookup("dimmed") {
            tag.set_foreground_rgba(Some(&theme.dimmed));
        }
    }

    fn update_overscroll(&self) {
        let (_, height) = self.create_pango_layout(Some("X")).pixel_size();
        self.set_bottom_margin(OVERSCROLL_LINES * height);
    }

    /// 2つの位置の間を一時的に強調する。duration はマイクロ秒
    pub fn add_fade(
        &self,
        start: &gtk::TextIter,
        end: &gtk::TextIter,
        color: gdk::RGBA,
        outline: bool,
        duration: i64,
    ) {
        if !self.is_realized() {
            return;
        }
        let buffer = self.buffer();
        let imp = self.imp();
        imp.fades.borrow_mut().push(Fade {
            start: buffer.create_mark(None, start, true),
            end: buffer.create_mark(None, end, true),
            color,
            outline,
            started: glib::monotonic_time(),
            duration,
        });
        if imp.fade_tick.borrow().is_some() {
            return;
        }
        let tick = self.add_tick_callback(|view, _| {
            let imp = view.imp();
            let buffer = view.buffer();
            let now = glib::monotonic_time();
            imp.fades.borrow_mut().retain(|fade| {
                let active = now <= fade.started + fade.duration;
                if !active {
                    buffer.delete_mark(&fade.start);
                    buffer.delete_mark(&fade.end);
                }
                active
            });
            view.queue_draw();
            if imp.fades.borrow().is_empty() {
                // Break で破棄されるため、remove() による二重の破棄を避ける
                std::mem::forget(imp.fade_tick.take());
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        imp.fade_tick.replace(Some(tick));
    }
}

mod commit_imp {
    use super::*;

    #[derive(Default)]
    pub struct CommitMessageView;

    #[glib::object_subclass]
    impl ObjectSubclass for CommitMessageView {
        const NAME: &'static str = "CommitMessageSourceView";
        type Type = super::CommitMessageView;
        type ParentType = gsv::View;
    }

    impl ObjectImpl for CommitMessageView {
        fn constructed(&self) {
            self.parent_constructed();
            let view = self.obj();
            settings::bind_view(
                &*view,
                &[
                    ("indent-width", "tab-width"),
                    (
                        "insert-spaces-instead-of-tabs",
                        "insert-spaces-instead-of-tabs",
                    ),
                ],
            );
            settings::bind_view(
                &view.space_drawer(),
                &[("enable-space-drawer", "enable-matrix")],
            );
        }
    }

    impl WidgetImpl for CommitMessageView {}
    impl TextViewImpl for CommitMessageView {}
    impl ViewImpl for CommitMessageView {}
}

glib::wrapper! {
    pub struct CommitMessageView(ObjectSubclass<commit_imp::CommitMessageView>)
        @extends gsv::View, gtk::TextView, gtk::Widget,
        @implements gtk::Accessible, gtk::AccessibleText, gtk::Buildable, gtk::ConstraintTarget, gtk::Scrollable;
}
