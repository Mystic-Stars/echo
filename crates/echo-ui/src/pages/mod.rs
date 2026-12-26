//! 每个页面一个模块，各自只碰自己的 `<Page>Data` 全局，互不依赖，方便并行开发。
//!
//! 约定：`pub fn setup(ui: &AppWindow, ctx: &Rc<AppCtx>)` —— 只做连接（设置初值、挂回调、
//! 订阅 `ctx.on_page_shown`），耗时的查询放到页面第一次显示时。

use std::rc::Rc;

use slint::{Model, VecModel};

use crate::AppWindow;
use crate::app::AppCtx;

pub mod achievement;
mod app_picker;
pub(crate) mod archive;
pub mod home;
pub mod keyboard;
mod live;
pub mod notifications;
pub mod report;
pub mod screen;
pub mod settings;
pub mod sync;
pub(crate) mod timeline;

pub fn setup_all(ui: &AppWindow, ctx: &Rc<AppCtx>) {
    app_picker::setup(ui, ctx);
    timeline::setup(ui);
    home::setup(ui, ctx);
    screen::setup(ui, ctx);
    keyboard::setup(ui, ctx);
    notifications::setup(ui, ctx);
    settings::setup(ui, ctx);
    report::setup(ui, ctx);
    achievement::setup(ui, ctx);
}

/// 保持模型和未变行的身份，避免每次刷新都重建 Slint 重复项、打断动画。
/// 一次通知所有新增行（尤其是首次加载热力图时）。
fn sync_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, items: Vec<T>) {
    let old = model.row_count();
    let new = items.len();
    let mut items = items.into_iter();
    for (i, item) in items.by_ref().take(old).enumerate() {
        if model.row_data(i).as_ref() != Some(&item) {
            model.set_row_data(i, item);
        }
    }
    if new > old {
        model.extend(items);
    } else {
        for i in (new..old).rev() {
            model.remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_keeps_equal_rows_and_handles_growth_and_shrinkage() {
        let first = Rc::new(1);
        let model = VecModel::from(vec![first.clone(), Rc::new(2)]);
        sync_model(&model, vec![Rc::new(1), Rc::new(3), Rc::new(4)]);
        assert!(Rc::ptr_eq(&model.row_data(0).unwrap(), &first));
        assert!(model.iter().map(|v| *v).eq([1, 3, 4]));
        sync_model(&model, vec![Rc::new(5)]);
        assert!(model.iter().map(|v| *v).eq([5]));
        sync_model(&model, vec![]);
        assert_eq!(model.row_count(), 0);
    }
}
