// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) 2002-2009 Stephen Kennedy <stevek@gnome.org>
// Copyright (C) 2010-2013 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2010-2026 Kai Willadsen <kai.willadsen@gmail.com>
// Copyright (C) 2010-2011, 2013, 2018 Kai Willadsen <kai.willadsen@gmail.com>
// Meld の meld/preferences.py、meld/ui/columnlist.py、meld/ui/listwidget.py を Rust へ移植したもの

// gtk::ColumnView には、セルの編集と並べ替えの機能がない
#![allow(deprecated)]

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gettextrs::gettext;
use gtk::{gdk, gio, glib};
use sourceview5 as gsv;

use crate::config::RESOURCE_BASE;
use crate::filters::{FilterType, compile};
use crate::settings::settings;

pub fn dialog() -> adw::PreferencesDialog {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/preferences.ui"));
    let default = gio::SettingsBindFlags::DEFAULT;
    let inverted = default | gio::SettingsBindFlags::INVERT_BOOLEAN;
    let bindings = [
        ("custom-font", "fontpicker", "font", default),
        ("indent-width", "spinbutton_tabsize", "value", default),
        (
            "highlight-current-line",
            "checkbutton_highlight_current_line",
            "active",
            default,
        ),
        (
            "show-line-numbers",
            "checkbutton_show_line_numbers",
            "active",
            default,
        ),
        (
            "highlight-syntax",
            "syntax_highlighting_switch_row",
            "enable-expansion",
            default,
        ),
        (
            "enable-space-drawer",
            "checkbutton_show_whitespace",
            "active",
            default,
        ),
        (
            "custom-editor-command",
            "custom_edit_command_entry",
            "text",
            default,
        ),
        (
            "folder-shallow-comparison",
            "checkbutton_shallow_compare",
            "enable-expansion",
            default,
        ),
        (
            "folder-filter-text",
            "checkbutton_folder_filter_text",
            "active",
            default,
        ),
        (
            "folder-ignore-symlinks",
            "checkbutton_ignore_symlinks",
            "active",
            default,
        ),
        (
            "vc-show-commit-margin",
            "checkbutton_show_commit_margin",
            "active",
            default,
        ),
        (
            "show-overview-map",
            "checkbutton_show_overview_map",
            "active",
            default,
        ),
        (
            "vc-commit-margin",
            "spinbutton_commit_margin",
            "value",
            default,
        ),
        (
            "vc-break-commit-message",
            "checkbutton_break_commit_lines",
            "active",
            default,
        ),
        (
            "ignore-blank-lines",
            "checkbutton_ignore_blank_lines",
            "active",
            default,
        ),
        // 値の結び付けにより sensitive が書き込みの可否で上書きされるため、その後に設定する
        (
            "vc-show-commit-margin",
            "spinbutton_commit_margin",
            "sensitive",
            default,
        ),
        (
            "vc-show-commit-margin",
            "checkbutton_break_commit_lines",
            "sensitive",
            default,
        ),
        (
            "use-system-editor",
            "system_editor_checkbutton",
            "enable-expansion",
            inverted,
        ),
        (
            "use-system-font",
            "custom_font_switch_row",
            "enable-expansion",
            inverted,
        ),
        (
            "folder-shallow-comparison",
            "checkbutton_folder_filter_text",
            "sensitive",
            inverted,
        ),
    ];
    for (key, id, property, flags) in bindings {
        let object: glib::Object = builder.object(id).unwrap();
        settings().bind(key, &object, property).flags(flags).build();
    }
    setup_choices(&builder);
    setup_scheme(&builder);
    for (id, content) in [
        (
            "file_filters_vbox",
            filter_list("filename-filters", FilterType::Shell),
        ),
        (
            "text_filters_vbox",
            filter_list("text-filters", FilterType::Regex),
        ),
        ("column_list_vbox", ColumnList::new().root.clone()),
    ] {
        content.set_vexpand(true);
        builder.object::<gtk::Box>(id).unwrap().append(&content);
    }
    let root: adw::PreferencesDialog = builder.object("root").unwrap();
    // 既定では幅が600以下の場合にだけタブを下部へ移すため、それより広くても文字が省略される
    let content = root.child().unwrap();
    let width = content.measure(gtk::Orientation::Horizontal, -1).1;
    root.set_content_width(width.max(800));
    if let (Some(bin), Some(bar)) = (
        descendant::<adw::BreakpointBin>(&content),
        descendant::<adw::ViewSwitcherBar>(&content),
    ) {
        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            f64::from(width - 1),
            adw::LengthUnit::Px,
        ));
        breakpoint.add_setter(&bar, "reveal", Some(&true.to_value()));
        bin.add_breakpoint(breakpoint);
    }
    root
}

/// AdwPreferencesDialog は、内部の部品を取得する方法を提供していない
fn descendant<T: IsA<gtk::Widget>>(widget: &gtk::Widget) -> Option<T> {
    std::iter::successors(widget.first_child(), gtk::Widget::next_sibling).find_map(|child| {
        child
            .downcast()
            .or_else(|child| descendant(&child).ok_or(()))
            .ok()
    })
}

fn setup_choices(builder: &gtk::Builder) {
    let rows: [(&str, &str, Vec<(String, glib::Variant)>); 6] = [
        (
            "style_variant_combo_row",
            "style-variant",
            vec![
                (gettext("Follow System"), "default".to_variant()),
                (gettext("Light"), "force-light".to_variant()),
                (gettext("Dark"), "force-dark".to_variant()),
            ],
        ),
        (
            "text_wrapping_combo_row",
            "wrap-mode",
            vec![
                (gettext("Never"), "none".to_variant()),
                (gettext("At Spaces"), "word".to_variant()),
                (gettext("Anywhere"), "char".to_variant()),
            ],
        ),
        (
            "tab_character_combo_row",
            "insert-spaces-instead-of-tabs",
            vec![
                (gettext("Tab"), false.to_variant()),
                (gettext("Spaces"), true.to_variant()),
            ],
        ),
        (
            "timestamp_resolution_combo_row",
            "folder-time-resolution",
            vec![
                (gettext("1ns (ext4)"), 1.to_variant()),
                (gettext("100ns (NTFS)"), 100.to_variant()),
                (gettext("1s (ext2/ext3)"), 1_000_000_000.to_variant()),
                (gettext("2s (VFAT)"), 2_000_000_000.to_variant()),
                (gettext("Ignore timestamp"), (-1).to_variant()),
            ],
        ),
        (
            "version_order_combo_row",
            "vc-left-is-local",
            vec![
                (
                    gettext("Left is remote, right is local"),
                    false.to_variant(),
                ),
                (gettext("Left is local, right is remote"), true.to_variant()),
            ],
        ),
        (
            "merge_order_combo_row",
            "vc-merge-file-order",
            vec![
                (
                    gettext("Remote, merge, local"),
                    "remote-merge-local".to_variant(),
                ),
                (
                    gettext("Local, merge, remote"),
                    "local-merge-remote".to_variant(),
                ),
            ],
        ),
    ];
    for (id, key, choices) in rows {
        let row: adw::ComboRow = builder.object(id).unwrap();
        let (labels, values): (Vec<String>, Vec<glib::Variant>) = choices.into_iter().unzip();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        row.set_model(Some(&gtk::StringList::new(&labels)));
        let known = values.clone();
        // 一覧にない値が設定されている場合は、変更されるまでその値を維持する
        settings()
            .bind(key, &row, "selected")
            .mapping(move |current, _| {
                let index = known.iter().position(|value| value == current);
                let index = index.map_or(gtk::INVALID_LIST_POSITION, |index| index as u32);
                Some(index.to_value())
            })
            .set_mapping(move |selected, _| {
                values.get(selected.get::<u32>().ok()? as usize).cloned()
            })
            .build();
    }
}

fn setup_scheme(builder: &gtk::Builder) {
    let button: gsv::StyleSchemeChooserButton =
        builder.object("style_scheme_chooser_button").unwrap();
    settings()
        .bind("style-scheme", &button, "style-scheme")
        .mapping(|id, _| {
            let scheme = gsv::StyleSchemeManager::default().scheme(id.str()?);
            scheme.map(|scheme| scheme.to_value())
        })
        .set_mapping(|scheme, _| {
            let scheme = scheme.get::<gsv::StyleScheme>().ok()?;
            Some(scheme.id().to_variant())
        })
        .build();
}

pub fn filter_list(key: &'static str, filter_type: FilterType) -> gtk::Box {
    let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/filter-list.ui"));
    let view: gtk::TreeView = builder.object("treeview").unwrap();
    let store: gtk::ListStore = builder.object("filter_list_store").unwrap();
    let is_valid = move |pattern: &str| compile(pattern, filter_type).is_some();

    let filters: Vec<(String, bool, String)> = settings().value(key).get().unwrap_or_default();
    for (label, active, pattern) in filters {
        let valid = is_valid(&pattern);
        let values: [(u32, &dyn ToValue); 4] =
            [(0, &label), (1, &active), (2, &pattern), (3, &valid)];
        store.insert_with_values(None, &values);
    }

    let column: gtk::TreeViewColumn = builder.object("pattern_column").unwrap();
    let validity: gtk::CellRendererPixbuf = builder.object("validity_renderer").unwrap();
    column.set_cell_data_func(&validity, |_, cell, model, iter| {
        let icon = (!model.get::<bool>(iter, 3)).then_some("dialog-warning-symbolic");
        cell.set_property("icon-name", icon);
    });

    let save = {
        let store = store.downgrade();
        Rc::new(move || {
            let Some(store) = store.upgrade() else { return };
            let mut filters = Vec::new();
            store.foreach(|model, _, iter| {
                let text = |column| {
                    model
                        .get::<Option<String>>(iter, column)
                        .unwrap_or_default()
                };
                filters.push((text(0), model.get::<bool>(iter, 1), text(2)));
                false
            });
            if let Err(e) = settings().set_value(key, &filters.to_variant()) {
                glib::g_warning!("meld", "{key}: {e}");
            }
        })
    };
    let button = |name: &str| builder.object::<gtk::Button>(name).unwrap();
    let (remove, up, down) = (button("remove"), button("move_up"), button("move_down"));
    let selected = |view: &gtk::TreeView| {
        let (model, iter) = view.selection().selected()?;
        let index = model.path(&iter).indices()[0];
        Some((iter, index))
    };
    let update_buttons = {
        let (view, store) = (view.downgrade(), store.downgrade());
        let buttons = (remove.clone(), up.clone(), down.clone());
        Rc::new(move || {
            let (Some(view), Some(store)) = (view.upgrade(), store.upgrade()) else {
                return;
            };
            let index = selected(&view).map(|(_, index)| index);
            let last = store.iter_n_children(None) - 1;
            buttons.0.set_sensitive(index.is_some());
            buttons
                .1
                .set_sensitive(index.is_some_and(|index| index > 0));
            buttons
                .2
                .set_sensitive(index.is_some_and(|index| index < last));
        })
    };
    update_buttons();
    view.selection().connect_changed({
        let update_buttons = update_buttons.clone();
        move |_| update_buttons()
    });
    store.connect_row_changed({
        let save = save.clone();
        move |_, _, _| save()
    });
    // ドラッグによる並べ替えは、行の挿入と削除として通知される
    store.connect_row_deleted({
        let (save, update_buttons) = (save.clone(), update_buttons.clone());
        move |_, _| {
            save();
            update_buttons();
        }
    });

    button("add").connect_clicked(glib::clone!(
        #[weak]
        store,
        move |_| {
            let (label, pattern) = (gettext("label"), gettext("pattern"));
            let values: [(u32, &dyn ToValue); 4] =
                [(0, &label), (1, &false), (2, &pattern), (3, &true)];
            store.insert_with_values(None, &values);
            save();
            update_buttons();
        }
    ));
    remove.connect_clicked(glib::clone!(
        #[weak]
        view,
        #[weak]
        store,
        move |_| {
            if let Some((iter, _)) = selected(&view) {
                store.remove(&iter);
            }
        }
    ));
    for (button, offset) in [(up, -1), (down, 1)] {
        button.connect_clicked(glib::clone!(
            #[weak]
            view,
            #[weak]
            store,
            move |_| {
                let Some((iter, index)) = selected(&view) else {
                    return;
                };
                let Some(other) = store.iter_nth_child(None, index + offset) else {
                    return;
                };
                store.swap(&iter, &other);
                // 入れ替えは row-changed では通知されないため、同じ値を設定して保存と選択を更新する
                let label: Option<String> = store.get(&iter, 0);
                store.set_value(&iter, 0, &label.to_value());
                view.selection().emit_by_name::<()>("changed", &[]);
            }
        ));
    }

    let set_text = |renderer: &str, column: u32| {
        let renderer: gtk::CellRendererText = builder.object(renderer).unwrap();
        renderer.connect_edited(glib::clone!(
            #[weak]
            store,
            move |_, path, text| {
                let Some(iter) = store.iter(&path) else {
                    return;
                };
                if column == 2 {
                    store.set(&iter, &[(2, &text), (3, &is_valid(text))]);
                } else {
                    store.set_value(&iter, column, &text.to_value());
                }
            }
        ));
    };
    set_text("cellrenderertext1", 0);
    set_text("cellrenderertext2", 2);
    let toggle: gtk::CellRendererToggle = builder.object("cellrenderertoggle1").unwrap();
    toggle.connect_toggled(glib::clone!(
        #[weak]
        store,
        move |toggle, path| {
            if let Some(iter) = store.iter(&path) {
                store.set_value(&iter, 1, &(!toggle.is_active()).to_value());
            }
        }
    ));
    builder.object("root").unwrap()
}

struct Column {
    name: &'static str,
    row: adw::SwitchRow,
    actions: gio::SimpleActionGroup,
}

/// フォルダ比較に表示する列の一覧
struct ColumnList {
    root: gtk::Box,
    list: gtk::ListBox,
    columns: RefCell<Vec<Column>>,
}

impl ColumnList {
    fn new() -> Rc<Self> {
        let builder = gtk::Builder::from_resource(&format!("{RESOURCE_BASE}/ui/column-list.ui"));
        let menu: gio::MenuModel = builder.object("row_menu").unwrap();
        let columns = Rc::new(Self {
            root: builder.object("root").unwrap(),
            list: builder.object("listbox").unwrap(),
            columns: RefCell::default(),
        });
        let mut available = vec![
            ("size", gettext("Size")),
            ("modification time", gettext("Modification time")),
            ("iso-time", gettext("Modification time (ISO)")),
            ("permissions", gettext("Permissions")),
        ];
        let saved: Vec<(String, bool)> =
            settings().value("folder-columns").get().unwrap_or_default();
        let position = |name: &str| saved.iter().position(|(known, _)| known == name);
        available.sort_by_key(|(name, _)| position(name).unwrap_or(usize::MAX));
        for (name, label) in available {
            let active = position(name).is_some_and(|index| saved[index].1);
            columns.add(name, &label, active, &menu);
        }
        columns.update_actions();
        // 一覧は、部品と同じ期間だけ保持する
        let kept = columns.clone();
        columns.root.connect_destroy(move |_| {
            kept.columns.take();
        });
        columns
    }

    fn add(self: &Rc<Self>, name: &'static str, label: &str, active: bool, menu: &gio::MenuModel) {
        let row = adw::SwitchRow::builder()
            .title(label)
            .active(active)
            .build();
        let columns = Rc::downgrade(self);
        row.connect_active_notify({
            let columns = columns.clone();
            move |_| {
                if let Some(columns) = columns.upgrade() {
                    columns.save();
                }
            }
        });

        let handle = gtk::Image::from_icon_name("list-drag-handle-symbolic");
        row.add_prefix(&handle);
        let source = gtk::DragSource::builder()
            .actions(gdk::DragAction::MOVE)
            .build();
        source.connect_prepare(glib::clone!(
            #[weak]
            row,
            #[upgrade_or]
            None,
            move |_, _, _| Some(gdk::ContentProvider::for_value(&row.to_value()))
        ));
        source.connect_drag_begin(glib::clone!(
            #[weak]
            row,
            move |source, _| source.set_icon(Some(&gtk::WidgetPaintable::new(Some(&row))), 0, 0)
        ));
        handle.add_controller(source);
        let target = gtk::DropTarget::new(adw::SwitchRow::static_type(), gdk::DragAction::MOVE);
        target.connect_drop({
            let columns = columns.clone();
            move |target, value, _, _| {
                let target = target.widget().and_downcast::<adw::SwitchRow>();
                let source = value.get::<adw::SwitchRow>().ok();
                if let (Some(columns), Some(source), Some(target)) =
                    (columns.upgrade(), source, target)
                {
                    columns.move_row(&source, target.index());
                }
                true
            }
        });
        row.add_controller(target);

        let actions = gio::SimpleActionGroup::new();
        for (name, offset) in [("move-up", -1), ("move-down", 1)] {
            let action = gio::SimpleAction::new(name, None);
            let columns = columns.clone();
            action.connect_activate(glib::clone!(
                #[weak]
                row,
                move |_, _| {
                    if let Some(columns) = columns.upgrade() {
                        columns.move_row(&row, row.index() + offset);
                    }
                }
            ));
            actions.add_action(&action);
        }
        let button = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .menu_model(menu)
            .valign(gtk::Align::Center)
            .tooltip_text(gettext("Column options"))
            .css_classes(["flat"])
            .build();
        button.insert_action_group("row", Some(&actions));
        row.add_suffix(&button);
        self.list.append(&row);
        self.columns
            .borrow_mut()
            .push(Column { name, row, actions });
    }

    fn move_row(&self, row: &adw::SwitchRow, position: i32) {
        let mut columns = self.columns.borrow_mut();
        let Some(current) = columns.iter().position(|column| column.row == *row) else {
            return;
        };
        let position = position.clamp(0, columns.len() as i32 - 1);
        let column = columns.remove(current);
        columns.insert(position as usize, column);
        drop(columns);
        self.list.remove(row);
        self.list.insert(row, position);
        self.update_actions();
        self.save();
    }

    fn update_actions(&self) {
        let columns = self.columns.borrow();
        for (index, column) in columns.iter().enumerate() {
            for (name, enabled) in [
                ("move-up", index > 0),
                ("move-down", index + 1 < columns.len()),
            ] {
                let action = column
                    .actions
                    .lookup_action(name)
                    .and_downcast::<gio::SimpleAction>();
                action.unwrap().set_enabled(enabled);
            }
        }
    }

    fn save(&self) {
        let columns = self.columns.borrow();
        let value: Vec<(&str, bool)> = columns
            .iter()
            .map(|column| (column.name, column.row.is_active()))
            .collect();
        if let Err(e) = settings().set_value("folder-columns", &value.to_variant()) {
            glib::g_warning!("meld", "{e}");
        }
    }
}
