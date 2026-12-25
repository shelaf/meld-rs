// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2019 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/actiongutter.py を Rust へ移植したもの

use std::cell::{Cell, OnceCell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, gio, glib, graphene, gsk, prelude::*};

use super::source_view::MeldSourceView;
use super::{Comparison, line_for_y, y_for_line};
use crate::config::RESOURCE_BASE;
use crate::matchers::myers::{DiffChunk, Tag};
use crate::style;

const ICON_SIZE: i32 = 16;

/// Shift または Ctrl キーで切り替わる、変更に対する操作の種類
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActionMode {
    #[default]
    Replace,
    Delete,
    Insert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkAction {
    Replace,
    Delete,
    CopyUp,
    CopyDown,
}

type Handler = Box<dyn Fn(ChunkAction, DiffChunk)>;

mod imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::ActionGutter)]
    pub struct ActionGutter {
        #[property(get, construct_only)]
        source_view: RefCell<Option<MeldSourceView>>,
        #[property(get, construct_only)]
        target_view: RefCell<Option<MeldSourceView>>,
        #[property(get, construct_only)]
        points_left: Cell<bool>,
        pub mode: Cell<ActionMode>,
        pub chunks: RefCell<Vec<DiffChunk>>,
        pub handler: RefCell<Option<Handler>>,
        pub comparison: OnceCell<(std::rc::Rc<Comparison>, usize)>,
        /// 描画済みのボタンの範囲と対応する変更
        buttons: RefCell<Vec<(graphene::Rect, DiffChunk)>>,
        pointer: Cell<Option<DiffChunk>>,
        pressed: Cell<Option<DiffChunk>>,
        copy_target: Cell<Option<DiffChunk>>,
        popover: OnceCell<gtk::PopoverMenu>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for ActionGutter {
        const NAME: &'static str = "ActionGutter";
        type Type = super::ActionGutter;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_css_name("action-gutter");
        }
    }

    #[glib::derived_properties]
    impl ObjectImpl for ActionGutter {
        fn constructed(&self) {
            self.parent_constructed();
            let gutter = self.obj();
            for view in [gutter.source_view(), gutter.target_view()]
                .into_iter()
                .flatten()
            {
                view.connect_editable_notify(glib::clone!(
                    #[weak]
                    gutter,
                    move |_| gutter.queue_draw()
                ));
            }

            let click = gtk::GestureClick::new();
            click.connect_pressed(glib::clone!(
                #[weak]
                gutter,
                move |_, _, x, y| {
                    let imp = gutter.imp();
                    imp.pressed.set(imp.button_at(x, y).map(|(_, chunk)| chunk));
                    gutter.queue_draw();
                }
            ));
            click.connect_released(glib::clone!(
                #[weak]
                gutter,
                move |_, _, x, y| {
                    let imp = gutter.imp();
                    let pressed = imp.pressed.take();
                    let released = imp
                        .button_at(x, y)
                        .filter(|(_, chunk)| Some(*chunk) == pressed);
                    if let Some((area, chunk)) = released {
                        imp.activate(area, chunk);
                    }
                    gutter.queue_draw();
                }
            ));
            gutter.add_controller(click);

            let motion = gtk::EventControllerMotion::new();
            motion.connect_motion(glib::clone!(
                #[weak]
                gutter,
                move |_, x, y| {
                    let chunk = gutter.imp().button_at(x, y).map(|(_, chunk)| chunk);
                    gutter.imp().set_pointer(chunk);
                }
            ));
            motion.connect_leave(glib::clone!(
                #[weak]
                gutter,
                move |_| gutter.imp().set_pointer(None)
            ));
            gutter.add_controller(motion);

            let actions = gio::SimpleActionGroup::new();
            for (name, action) in [
                ("chunk-copy-up", ChunkAction::CopyUp),
                ("chunk-copy-down", ChunkAction::CopyDown),
            ] {
                let entry = gio::SimpleAction::new(name, None);
                entry.connect_activate(glib::clone!(
                    #[weak]
                    gutter,
                    move |_, _| {
                        if let Some(chunk) = gutter.imp().copy_target.take() {
                            gutter.imp().emit(action, chunk);
                        }
                    }
                ));
                actions.add_action(&entry);
            }
            gutter.insert_action_group("gutter", Some(&actions));

            let builder =
                gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filediff-menus.ui"));
            let model: gio::MenuModel = builder.object("gutter-copy-action-menu").unwrap();
            let popover = gtk::PopoverMenu::from_model(Some(&model));
            popover.set_parent(&*gutter);
            popover.set_position(if gutter.points_left() {
                gtk::PositionType::Left
            } else {
                gtk::PositionType::Right
            });
            self.popover.set(popover).unwrap();
        }

        fn dispose(&self) {
            if let Some(popover) = self.popover.get() {
                popover.unparent();
            }
        }
    }

    impl WidgetImpl for ActionGutter {
        fn size_allocate(&self, width: i32, height: i32, baseline: i32) {
            self.parent_size_allocate(width, height, baseline);
            if let Some(popover) = self.popover.get() {
                popover.present();
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            self.buttons.borrow_mut().clear();
            let gutter = self.obj();
            let Some(view) = gutter.source_view().filter(|view| view.is_realized()) else {
                return;
            };
            let (width, height) = (gutter.width() as f32, gutter.height() as f32);
            let top = view.visible_rect().y();
            let origin = view.compute_point(&*gutter, &graphene::Point::zero());
            let offset = origin.map_or(0.0, |point| point.y()) - top as f32;
            let first = line_for_y(&view, top);
            let last = line_for_y(&view, top + height as i32) + 1;
            let theme = style::theme();

            snapshot.push_clip(&graphene::Rect::new(0.0, 0.0, width, height));
            let chunks = self.chunks.borrow();
            let visible = chunks
                .iter()
                .filter(|c| c.end_a >= first && c.start_a <= last);
            for chunk in visible {
                let start = y_for_line(&view, chunk.start_a);
                let size = (y_for_line(&view, chunk.end_a) - start + 1).max(2) as f32;
                let y = start as f32 + offset;
                let color = theme.change(chunk.tag);
                if chunk.start_a != chunk.end_a {
                    let area = graphene::Rect::new(0.0, y, width, size);
                    snapshot.append_color(&color.fill, &area);
                    if self.is_current(chunk) {
                        snapshot.append_color(&theme.current_chunk, &area);
                    }
                }
                for y in [y, y + size - 1.0] {
                    snapshot.append_color(&color.line, &graphene::Rect::new(0.0, y, width, 1.0));
                }

                let Some(action) = self.available_action(chunk) else {
                    continue;
                };
                let line_height = y_for_line(&view, chunk.start_a + 1) - start;
                let area = graphene::Rect::new(1.0, y + 1.0, width - 2.0, line_height as f32 - 2.0);
                self.draw_button(snapshot, &area, action, chunk);
                self.buttons.borrow_mut().push((area, *chunk));
            }
            snapshot.pop();
        }
    }

    impl ActionGutter {
        fn is_current(&self, chunk: &DiffChunk) -> bool {
            let Some((comparison, pane)) = self.comparison.get() else {
                return false;
            };
            let index = comparison
                .differ
                .borrow()
                .locate_chunk(*pane, chunk.start_a)
                .current;
            index.is_some() && index == comparison.current_chunk.get()
        }

        fn draw_button(
            &self,
            snapshot: &gtk::Snapshot,
            area: &graphene::Rect,
            mode: ActionMode,
            chunk: &DiffChunk,
        ) {
            let gutter = self.obj();
            let alpha = match Some(*chunk) {
                c if c == self.pressed.get() => 0.3,
                c if c == self.pointer.get() => 0.15,
                _ => 0.0,
            };
            if alpha > 0.0 {
                // libadwaita のボタンと同じ形と色
                let color = gutter.color();
                let radius = (area.width().min(area.height()) / 2.0).min(9.0);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(*area, radius));
                snapshot.append_color(&color.with_alpha(color.alpha() * alpha), area);
                snapshot.pop();
            }
            let icon = match (mode, gutter.points_left()) {
                (ActionMode::Delete, _) => "meld-change-delete",
                (ActionMode::Insert, _) => "meld-change-copy",
                (ActionMode::Replace, true) => "meld-change-apply-left",
                (ActionMode::Replace, false) => "meld-change-apply-right",
            };
            let icon = gtk::IconTheme::for_display(&gutter.display()).lookup_icon(
                icon,
                &[],
                ICON_SIZE,
                gutter.scale_factor(),
                gtk::TextDirection::Ltr,
                gtk::IconLookupFlags::empty(),
            );
            let size = (ICON_SIZE as f32).min(area.width()).min(area.height());
            snapshot.save();
            snapshot.translate(&graphene::Point::new(
                area.x() + (area.width() - size) / 2.0,
                area.y() + (area.height() - size) / 2.0,
            ));
            icon.snapshot(snapshot, size.into(), size.into());
            snapshot.restore();
        }

        fn button_at(&self, x: f64, y: f64) -> Option<(graphene::Rect, DiffChunk)> {
            let point = graphene::Point::new(x as f32, y as f32);
            self.buttons
                .borrow()
                .iter()
                .find(|(area, _)| area.contains_point(&point))
                .copied()
        }

        fn set_pointer(&self, chunk: Option<DiffChunk>) {
            if self.pointer.replace(chunk) != chunk {
                self.obj().queue_draw();
            }
        }

        fn emit(&self, action: ChunkAction, chunk: DiffChunk) {
            if let Some(handler) = &*self.handler.borrow() {
                handler(action, chunk);
            }
        }

        fn activate(&self, area: graphene::Rect, chunk: DiffChunk) {
            match self.available_action(&chunk) {
                Some(ActionMode::Replace) => self.emit(ChunkAction::Replace, chunk),
                Some(ActionMode::Delete) => self.emit(ChunkAction::Delete, chunk),
                Some(ActionMode::Insert) => {
                    self.copy_target.set(Some(chunk));
                    let popover = self.popover.get().unwrap();
                    popover.set_pointing_to(Some(&gdk::Rectangle::new(
                        area.x() as i32,
                        area.y() as i32,
                        area.width() as i32,
                        area.height() as i32,
                    )));
                    popover.popup();
                }
                None => {}
            }
        }

        fn available_action(&self, chunk: &DiffChunk) -> Option<ActionMode> {
            let gutter = self.obj();
            let editable =
                |view: Option<MeldSourceView>| view.is_some_and(|view| view.is_editable());
            let source = editable(gutter.source_view());
            super::classify(
                self.mode.get(),
                source,
                editable(gutter.target_view()),
                chunk,
            )
        }
    }
}

/// 変更の内容とペインの編集可否から、実行できる操作を決める
fn classify(mode: ActionMode, source: bool, target: bool, chunk: &DiffChunk) -> Option<ActionMode> {
    let empty_source = chunk.start_a == chunk.end_a;
    if (!source && !target) || empty_source || chunk.tag == Tag::Insert {
        return None;
    }
    if !target {
        return Some(ActionMode::Delete);
    }
    match mode {
        ActionMode::Delete if !source => None,
        // 複写先に内容がなければ、挿入と置換の結果は等しい
        ActionMode::Insert if chunk.start_b == chunk.end_b => Some(ActionMode::Replace),
        mode => Some(mode),
    }
}

glib::wrapper! {
    /// 隣のペインへ変更を適用するボタンを表示する
    pub struct ActionGutter(ObjectSubclass<imp::ActionGutter>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl ActionGutter {
    /// pane は変更元のペイン
    pub fn setup(
        &self,
        comparison: std::rc::Rc<Comparison>,
        pane: usize,
        handler: impl Fn(ChunkAction, DiffChunk) + 'static,
    ) {
        let _ = self.imp().comparison.set((comparison, pane));
        self.imp().handler.replace(Some(Box::new(handler)));
    }

    pub fn set_chunks(&self, chunks: Vec<DiffChunk>) {
        self.imp().chunks.replace(chunks);
        self.queue_draw();
    }

    pub fn set_mode(&self, mode: ActionMode) {
        self.imp().mode.set(mode);
        self.queue_draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 元の test_gutterrendererchunk.py と同じ組み合わせ
    #[test]
    fn available_actions() {
        use ActionMode::{Delete, Insert, Replace};
        let chunk = |tag, end_b| DiffChunk {
            tag,
            start_a: 0,
            end_a: 1,
            start_b: 0,
            end_b,
        };
        let (replace, delete) = (chunk(Tag::Replace, 1), chunk(Tag::Delete, 0));
        // 複写元、複写先の順に、編集可否の組み合わせごとの結果を並べる
        let editable = [(true, true), (true, false), (false, true), (false, false)];
        for (mode, chunk, expected) in [
            (
                Replace,
                &replace,
                [Some(Replace), Some(Delete), Some(Replace), None],
            ),
            (
                Replace,
                &delete,
                [Some(Replace), Some(Delete), Some(Replace), None],
            ),
            (Delete, &replace, [Some(Delete), Some(Delete), None, None]),
            (Delete, &delete, [Some(Delete), Some(Delete), None, None]),
            (
                Insert,
                &replace,
                [Some(Insert), Some(Delete), Some(Insert), None],
            ),
            (
                Insert,
                &delete,
                [Some(Replace), Some(Delete), Some(Replace), None],
            ),
            (Replace, &chunk(Tag::Insert, 1), [None; 4]),
        ] {
            let found = editable.map(|(source, target)| classify(mode, source, target, chunk));
            assert_eq!(found, expected, "{mode:?} {chunk:?}");
        }
    }
}
