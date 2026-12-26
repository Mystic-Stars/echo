//! 字体（S2）：把 `assets/fonts/` 里的字体编译进 exe，启动时注册到 Slint 共享的 fontique 字体集合。
//!
//! - build.rs 扫描 `assets/fonts/*.ttf|otf|ttc`，为每个文件生成一条 `include_bytes!`（`EMBEDDED_FONTS`）；
//! - 注册接口：`slint::fontique_011::shared_collection().register_fonts(..)`（slint 1.18 的
//!   `unstable-fontique-011` feature，注册后对整个进程的所有渲染器生效）；
//! - **HarmonyOS Sans SC 的 Regular / Medium / Bold 三个字重都在**时用它，否则整套界面回退到
//!   系统的 Microsoft YaHei UI（避免中英文、粗细混用两套字体）。
//!
//! 所以用户只要把官方的 `HarmonyOS_Sans_SC_{Regular,Medium,Bold}.ttf` 放进 `assets/fonts/`，
//! 重新编译即可自动生效，不需要改任何代码。

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use slint::fontique_011::fontique;

include!(concat!(env!("OUT_DIR"), "/embedded_fonts.rs"));

/// 首选字体家族（字体文件里的 typographic family name）。
pub const PREFERRED_FAMILY: &str = "HarmonyOS Sans SC";
/// 首选字体不完整时的系统字体。
pub const FALLBACK_FAMILY: &str = "Microsoft YaHei UI";
/// 首选字体必须具备的字重。
const REQUIRED_WEIGHTS: [f32; 3] = [400.0, 500.0, 700.0];

static DEFAULT_FAMILY: OnceLock<&'static str> = OnceLock::new();
static INSTALLED_FAMILIES: OnceLock<Vec<String>> = OnceLock::new();

/// 启动时 `register()` 决定的内置默认字体家族。
pub fn default_family() -> &'static str {
    DEFAULT_FAMILY.get().copied().unwrap_or(FALLBACK_FAMILY)
}

/// 枚举当前可用的系统与嵌入字体家族名（排除 `@` 开头的竖排字体，去重并按名称排序；进程内缓存一次）。
pub fn installed_families() -> &'static [String] {
    INSTALLED_FAMILIES.get_or_init(|| {
        let mut collection = slint::fontique_011::shared_collection();
        let mut by_lower: BTreeMap<String, String> = BTreeMap::new();
        for name in collection.family_names() {
            let trimmed = name.trim();
            if trimmed.is_empty() || trimmed.starts_with('@') {
                continue;
            }
            by_lower
                .entry(trimmed.to_ascii_lowercase())
                .or_insert_with(|| trimmed.to_string());
        }
        by_lower.into_values().collect()
    })
}

/// 将配置里的自定义字体解析为实际可用家族名；空值或本机不存在时回退默认字体。
pub fn resolve_family(custom: Option<&str>) -> &'static str {
    let Some(raw) = custom.map(str::trim).filter(|s| !s.is_empty()) else {
        return default_family();
    };
    if raw.eq_ignore_ascii_case(default_family()) {
        return default_family();
    }
    installed_families()
        .iter()
        .find(|name| name.eq_ignore_ascii_case(raw))
        .map(String::as_str)
        .unwrap_or_else(default_family)
}

/// 注册所有嵌入的字体，返回界面应使用的字体家族名（写入 `Theme.font-family`）。
///
/// 必须在选定 Slint 后端之后调用。
pub fn register() -> &'static str {
    let mut collection = slint::fontique_011::shared_collection();
    let mut weights: Vec<f32> = Vec::new();

    for (file, data) in EMBEDDED_FONTS {
        let blob = fontique::Blob::new(Arc::new(*data));
        let families = collection.register_fonts(blob, None);
        if families.is_empty() {
            echo_core::log_warn!("字体 {file} 无法识别，已忽略");
            continue;
        }
        for (family, infos) in families {
            let name = collection
                .family_name(family)
                .unwrap_or_default()
                .to_string();
            echo_core::log_info!("已注册字体 {file}：{name}（{} 个字形）", infos.len());
            if name.eq_ignore_ascii_case(PREFERRED_FAMILY) {
                weights.extend(infos.iter().map(|i| i.weight().value()));
            }
        }
    }

    let family = choose_family(&weights);
    let _ = DEFAULT_FAMILY.set(family);
    if family == FALLBACK_FAMILY {
        echo_core::log_info!(
            "{PREFERRED_FAMILY} 不完整（需要 Regular / Medium / Bold），界面使用 {FALLBACK_FAMILY}"
        );
    }
    family
}

/// 根据首选家族已注册的字重决定用哪个家族。
fn choose_family(preferred_weights: &[f32]) -> &'static str {
    let complete = REQUIRED_WEIGHTS
        .iter()
        .all(|w| preferred_weights.iter().any(|x| (x - w).abs() < 1.0));
    if complete {
        PREFERRED_FAMILY
    } else {
        FALLBACK_FAMILY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_all_three_weights() {
        assert_eq!(choose_family(&[]), FALLBACK_FAMILY);
        assert_eq!(choose_family(&[400.0]), FALLBACK_FAMILY);
        assert_eq!(choose_family(&[400.0, 700.0]), FALLBACK_FAMILY);
        assert_eq!(choose_family(&[700.0, 400.0, 500.0]), PREFERRED_FAMILY);
    }

    #[test]
    fn embedded_table_matches_assets() {
        // 至少包含仓库里现有的拉丁版 Regular
        assert!(
            EMBEDDED_FONTS
                .iter()
                .any(|(name, data)| name.ends_with(".ttf") && !data.is_empty())
        );
    }
}
