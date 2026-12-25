//! 应用详情页的编辑草稿。保存前不改变任何查询结果。
use std::collections::HashSet;

use echo_core::app_display::DisplayRules;
use echo_core::model::{AppId, AppInfo};
use echo_core::{Db, paths};
use slint::ComponentHandle;

use super::ScreenState;
use crate::{DisplayChoice, ScreenData};

pub(super) struct Editor {
    rules: DisplayRules,
    primary: AppInfo,
    choices: Vec<AppInfo>,
    pub selected: HashSet<AppId>,
    pub filter: String,
}

impl Editor {
    fn load(id: AppId) -> Option<Self> {
        let db = Db::open_readonly(&paths::db_path().ok()?).ok()?;
        let _snapshot = db.conn().unchecked_transaction().ok()?;
        let rules = DisplayRules::read(db.conn()).ok()?;
        let primary = db.app(id).ok()??;
        let mut choices = db.apps().ok()?;
        choices.retain(|a| rules.can_join(a.id, id));
        choices.sort_by_key(|a| {
            (
                rules.primary(a.id) != id,
                a.exe_name != primary.exe_name,
                a.label().to_lowercase(),
            )
        });
        let selected = choices
            .iter()
            .filter(|a| rules.primary(a.id) == id)
            .map(|a| a.id)
            .collect();
        Some(Self {
            rules,
            primary,
            choices,
            selected,
            filter: String::new(),
        })
    }

    pub fn toggle(&mut self, id: AppId) {
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
    }

    fn sync(&self, d: &ScreenData<'_>) {
        let rows: Vec<_> = self
            .choices
            .iter()
            .filter(|a| {
                self.filter.is_empty()
                    || [self.rules.label(a), a.label(), &a.exe_path]
                        .iter()
                        .any(|v| v.to_lowercase().contains(&self.filter))
            })
            .map(|a| DisplayChoice {
                id: a.id as i32,
                name: self.rules.label(a).into(),
                path: a.exe_path.as_str().into(),
                selected: self.selected.contains(&a.id),
            })
            .collect();
        d.set_selected_count(self.selected.len() as i32);
        d.set_choices(rows.as_slice().into());
    }

    fn save(&self, alias: &str) -> Result<(), &'static str> {
        let db = paths::db_path()
            .ok()
            .filter(|p| p.exists())
            .and_then(|p| Db::open(&p).ok())
            .ok_or("无法打开数据库")?;
        let members: Vec<_> = self
            .choices
            .iter()
            .filter(|a| self.selected.contains(&a.id))
            .collect();
        self.rules.save(&db, &self.primary, alias, &members)
    }
}

impl ScreenState {
    pub(super) fn edit_display(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ScreenData>();
        let Some(editor) = self.detail.get().and_then(Editor::load) else {
            d.set_display_error("读取应用列表失败，请稍后重试".into());
            return;
        };
        d.set_display_error(Default::default());
        d.set_original_name(editor.primary.label().into());
        d.set_original_path(editor.primary.exe_path.as_str().into());
        d.set_display_alias(
            editor
                .rules
                .alias(editor.primary.id)
                .unwrap_or_default()
                .into(),
        );
        editor.sync(&d);
        self.editor.replace(Some(editor));
        d.set_editing(true);
    }

    pub(super) fn update_editor(&self, update: impl FnOnce(&mut Editor)) {
        if let Some(ui) = self.ui.upgrade()
            && let Some(editor) = self.editor.borrow_mut().as_mut()
        {
            update(editor);
            editor.sync(&ui.global::<ScreenData>());
        }
    }

    pub(super) fn cancel_display(&self) {
        self.editor.take();
        if let Some(ui) = self.ui.upgrade() {
            let d = ui.global::<ScreenData>();
            d.set_editing(false);
            d.set_display_error(Default::default());
            d.set_original_name(Default::default());
            d.set_original_path(Default::default());
            d.set_display_alias(Default::default());
            d.set_choices(Default::default());
        }
    }

    pub(super) fn save_display(&self) {
        let Some(ui) = self.ui.upgrade() else { return };
        let d = ui.global::<ScreenData>();
        let result = self
            .editor
            .borrow()
            .as_ref()
            .map(|e| e.save(&d.get_display_alias()));
        match result {
            Some(Ok(())) => {
                self.cancel_display();
                self.refresh(false);
            }
            Some(Err(e)) => d.set_display_error(e.into()),
            None => {}
        }
    }
}
