//! 设置页「多端同步」分组：渠道选择、配置预览与保存、立即同步、同步前快照与回滚。
//!
//! 网络请求、快照读写都在后台线程调用 `echo_sync::service`（与 daemon 共用跨进程互斥锁）。
//! 界面保留当前桌面端设置行样式；只有需要写 `AppCtx` / 主题时回到界面线程执行。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use echo_core::config::{Sync as SyncSettings, SyncProvider};
use echo_core::daytime;
use echo_core::ipc::Request;
use echo_sync::login::{self, quark_agent};
use echo_sync::store::Credentials;
use sha2::{Digest, Sha256};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::AppCtx;
use crate::ipc_client::{DEFAULT_TIMEOUT, request};
use crate::{AppWindow, SettingsData, SyncSnapshotItem};

#[derive(Clone)]
struct PreviewToken {
    signature: String,
    revision: String,
}

#[derive(Clone)]
struct StoredCredentials {
    provider: Option<SyncProvider>,
    creds: Credentials,
}

/// 多端同步设置页的界面状态（Arc 字段可以交给后台线程）。
#[derive(Clone, Default)]
pub struct SyncState {
    seq: Arc<AtomicU64>,
    preview: Arc<Mutex<Option<PreviewToken>>>,
    stored: Arc<Mutex<Option<StoredCredentials>>>,
    rollback_id: Arc<Mutex<Option<String>>>,
    login_seq: Arc<AtomicU64>,
    login_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

#[derive(Debug)]
enum LoginEvent {
    Status(String),
    Token(String),
    Failed(String),
    Cancelled,
}

pub fn setup(ui: &AppWindow, ctx: &std::rc::Rc<AppCtx>, state: &SyncState) {
    let labels: Vec<slint::SharedString> =
        SyncProvider::ALL.iter().map(|p| p.label().into()).collect();
    ui.global::<SettingsData>()
        .set_sync_provider_options(ModelRc::new(VecModel::from(labels)));
    load_fields(ui, ctx, state);
    let data = ui.global::<SettingsData>();

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_preview(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SettingsData>().get_sync_busy() {
                return;
            }
            let (draft, creds, signature) = match gather(&ui, &c, &s) {
                Ok(v) => v,
                Err(e) => {
                    let d = ui.global::<SettingsData>();
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text(e.into());
                    return;
                }
            };
            let cfg = c.config().clone();
            let now = crate::clock::real_now();
            let seq = s.seq.fetch_add(1, Ordering::Relaxed) + 1;
            s.preview.lock().unwrap().take();
            {
                let d = ui.global::<SettingsData>();
                d.set_sync_busy(true);
                d.set_sync_preview_ok(false);
                d.set_sync_preview_text("正在连接存储服务并预览合并…".into());
            }
            let weak2 = ui.as_weak();
            let s2 = s.clone();
            let _ = std::thread::Builder::new()
                .name("echo-sync-preview".into())
                .spawn(move || {
                    let result = echo_sync::service::preview(&cfg, &draft, &creds, now);
                    let _ = weak2.upgrade_in_event_loop(move |ui| {
                        if seq != s2.seq.load(Ordering::Relaxed) {
                            return;
                        }
                        let d = ui.global::<SettingsData>();
                        d.set_sync_busy(false);
                        match result {
                            Ok(p) => {
                                d.set_sync_preview_ok(true);
                                d.set_sync_preview_text(p.summary.clone().into());
                                *s2.preview.lock().unwrap() = Some(PreviewToken {
                                    signature,
                                    revision: p.revision,
                                });
                                if let Some(updated) = &p.updated_credentials {
                                    *s2.stored.lock().unwrap() = Some(StoredCredentials {
                                        provider: Some(draft.provider),
                                        creds: updated.clone(),
                                    });
                                    d.set_sync_token("".into());
                                    d.set_sync_password("".into());
                                    if draft.provider.uses_token_credential() {
                                        d.set_sync_token_placeholder("已保存，留空沿用".into());
                                    } else {
                                        d.set_sync_password_placeholder("已保存，留空沿用".into());
                                    }
                                }
                            }
                            Err(e) => {
                                d.set_sync_preview_ok(false);
                                d.set_sync_preview_text(format!("预览失败：{e}").into());
                            }
                        }
                    });
                });
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SettingsData>().get_sync_busy() {
                return;
            }
            let (mut draft, creds, signature) = match gather(&ui, &c, &s) {
                Ok(v) => v,
                Err(e) => {
                    let d = ui.global::<SettingsData>();
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text(e.into());
                    return;
                }
            };
            let token = s.preview.lock().unwrap().clone();
            let Some(token) = token.filter(|t| t.signature == signature) else {
                let d = ui.global::<SettingsData>();
                d.set_sync_preview_ok(false);
                d.set_sync_preview_text("请先点击「预览合并」，确认结果后再保存启用。".into());
                return;
            };
            draft.enabled = true;
            let cfg = c.config().clone();
            let now = crate::clock::real_now();
            s.preview.lock().unwrap().take();
            {
                let d = ui.global::<SettingsData>();
                d.set_sync_busy(true);
                d.set_sync_preview_text("正在确认云端状态并保存…".into());
            }
            let (tx, rx) = std::sync::mpsc::channel::<Result<Credentials, String>>();
            let (draft2, creds2) = (draft.clone(), creds.clone());
            let _ = std::thread::Builder::new()
                .name("echo-sync-save".into())
                .spawn(move || {
                    let result = (|| -> Result<Credentials, String> {
                        let again = echo_sync::service::preview(&cfg, &draft2, &creds2, now)
                            .map_err(|e| e.to_string())?;
                        if again.revision != token.revision {
                            return Err("同步数据已变化，请重新点击「预览合并」后再保存。".into());
                        }
                        let final_creds = again.updated_credentials.unwrap_or(creds2);
                        echo_sync::store::save_credentials(&final_creds)
                            .map_err(|e| e.to_string())?;
                        Ok(final_creds)
                    })();
                    let _ = tx.send(result);
                });
            poll_save_result(ui.as_weak(), c.clone(), s.clone(), rx, draft);
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_now(move || {
            let Some(ui) = weak.upgrade() else { return };
            let sync = c.config().sync.clone();
            let d = ui.global::<SettingsData>();
            if !sync.enabled || !sync.is_configured() {
                d.set_sync_status_text("请先保存并启用多端同步".into());
                d.set_sync_status_danger(true);
                return;
            }
            d.set_sync_status_text("正在同步…".into());
            d.set_sync_status_danger(false);
            c.pipe.enqueue(|pipe| {
                if let Err(e) = request(pipe, &Request::SyncNow, DEFAULT_TIMEOUT) {
                    echo_core::log_warn!("通知后台同步失败：{e}");
                }
            });
            schedule_status_refresh(ui.as_weak(), c.config().record.time_zone());
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_auto_toggled(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if !d.get_sync_enabled() {
                d.set_sync_auto(false);
                return;
            }
            d.set_sync_auto(on);
            if !c.update_config(|cfg| cfg.sync.auto_sync = on) {
                echo_core::log_error!("保存多端同步自动开关失败");
            }
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_disable(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_busy() {
                return;
            }
            if c.update_config(|cfg| cfg.sync.enabled = false) {
                s.preview.lock().unwrap().take();
                d.set_sync_enabled(false);
                d.set_sync_auto(false);
                d.set_sync_status_text("已停用多端同步".into());
                d.set_sync_status_danger(false);
                d.set_sync_preview_ok(false);
                d.set_sync_preview_text("".into());
            } else {
                d.set_sync_status_text("保存配置失败，请检查数据目录写入权限。".into());
                d.set_sync_status_danger(true);
            }
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_open_provider_picker(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_busy() {
                return;
            }
            // 未配置时渠道列表不预选任何服务商
            let _ = c;
            d.set_sync_provider_picker_open(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_configure_provider(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_busy() {
                d.set_sync_provider_picker_open(false);
                return;
            }
            reset_browser_login(&ui, &s);
            let provider = SyncProvider::from_index(index.max(0) as usize);
            d.set_sync_provider_index(provider.index() as i32);
            let stored_provider = s.stored.lock().unwrap().as_ref().and_then(|s| s.provider);
            apply_provider_meta(&ui, provider, stored_provider);
            if provider.needs_directory() && d.get_sync_directory().trim().is_empty() {
                d.set_sync_directory("Echo-云同步".into());
            }
            s.preview.lock().unwrap().take();
            d.set_sync_preview_ok(false);
            d.set_sync_preview_text("".into());
            d.set_sync_provider_picker_open(false);
            d.set_sync_editing(true);
            let _ = c;
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_back_to_picker(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SettingsData>().get_sync_busy() {
                return;
            }
            reset_browser_login(&ui, &s);
            load_fields(&ui, &c, &s);
            ui.global::<SettingsData>()
                .set_sync_provider_picker_open(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_cancel_edit(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SettingsData>().get_sync_busy() {
                return;
            }
            reset_browser_login(&ui, &s);
            load_fields(&ui, &c, &s);
        });
    }

    {
        let (weak, s) = (ui.as_weak(), state.clone());
        data.on_sync_login(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_busy() {
                return;
            }
            let provider = SyncProvider::from_index(d.get_sync_provider_index().max(0) as usize);
            if d.get_sync_login_busy() {
                reset_browser_login(&ui, &s);
                d.set_sync_login_text("已取消登录。".into());
                return;
            }
            if !provider.uses_token_credential() {
                return;
            }
            if matches!(provider, SyncProvider::Quark | SyncProvider::Weiyun) {
                let directory = d.get_sync_directory().trim().to_owned();
                let work_dir = if directory.is_empty() {
                    "Echo-云同步".to_owned()
                } else {
                    directory
                };
                start_browser_login(&ui, &s, provider, work_dir);
            } else {
                let url = match login::login_initial_url(provider) {
                    Some(url) => url.to_owned(),
                    None => d.get_sync_provider_site().to_string(),
                };
                if open_in_browser(&url) {
                    d.set_sync_login_text(
                        "已在默认浏览器中打开登录页；登录后请按上方说明复制凭据并粘贴到「登录凭据」。"
                            .into(),
                    );
                } else {
                    d.set_sync_login_text(
                        "无法打开默认浏览器，请手动访问官方登录页并粘贴凭据。".into(),
                    );
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        data.on_sync_open_provider_site(move || {
            let Some(ui) = weak.upgrade() else { return };
            let site = ui
                .global::<SettingsData>()
                .get_sync_provider_site()
                .to_string();
            if !open_in_browser(&site) {
                echo_core::log_warn!("打开存储服务官网失败");
            }
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_open_snapshots(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SettingsData>().get_sync_busy() {
                return;
            }
            let tz = c.config().record.time_zone();
            let items = snapshot_items(&tz);
            let d = ui.global::<SettingsData>();
            d.set_sync_snapshot_count(items.len() as i32);
            d.set_sync_snapshots(ModelRc::new(VecModel::from(items)));
            d.set_sync_snapshots_open(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_rollback_request(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_rollback_busy() {
                return;
            }
            let id_text = id.to_string();
            *s.rollback_id.lock().unwrap() = Some(id_text.clone());
            let tz = c.config().record.time_zone();
            let when = snapshot_when(&id_text, &tz).unwrap_or_else(|| "所选".into());
            let message = format!(
                "将回滚到 {when} 的快照：本机设置、成就和已合并的其他设备数据会恢复到快照时间点，同步配置与凭据保留。回滚后的状态会在下一次同步时作为本机新版本提交。"
            );
            d.set_sync_rollback_message(message.into());
            d.set_confirm_sync_rollback(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_confirm_rollback(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SettingsData>();
            if d.get_sync_rollback_busy() {
                return;
            }
            let Some(id) = s.rollback_id.lock().unwrap().clone() else {
                d.set_confirm_sync_rollback(false);
                return;
            };
            d.set_sync_rollback_busy(true);
            let (tx, rx) =
                std::sync::mpsc::channel::<Result<echo_sync::snapshots::RollbackReport, String>>();
            let _ = std::thread::Builder::new()
                .name("echo-sync-rollback".into())
                .spawn(move || {
                    let result =
                        echo_sync::service::rollback_snapshot(&id).map_err(|e| e.to_string());
                    let _ = tx.send(result);
                });
            poll_rollback_result(ui.as_weak(), c.clone(), s.clone(), rx);
        });
    }
}

/// 从磁盘重新读取配置并刷新同步设置字段（进入分组 / 切回设置页时调用）。
pub fn on_shown(ui: &AppWindow, ctx: &AppCtx, state: &SyncState) {
    load_fields(ui, ctx, state);
}

fn apply_provider_meta(
    ui: &AppWindow,
    provider: SyncProvider,
    stored_provider: Option<SyncProvider>,
) {
    let d = ui.global::<SettingsData>();
    let (endpoint_placeholder, token_placeholder, help, site) = provider_meta(provider);
    d.set_sync_provider_name(provider.label().into());
    d.set_sync_provider_needs_endpoint(provider.needs_endpoint());
    d.set_sync_provider_needs_directory(provider.needs_directory());
    d.set_sync_provider_uses_token(provider.uses_token_credential());
    d.set_sync_provider_is_webdav(provider.is_webdav());
    d.set_sync_provider_is_ftps(provider == SyncProvider::Ftps);
    d.set_sync_provider_is_smb(provider.is_smb());
    d.set_sync_endpoint_placeholder(endpoint_placeholder.into());
    d.set_sync_provider_help(help.into());
    d.set_sync_provider_site(site.into());
    d.set_sync_login_auto(matches!(
        provider,
        SyncProvider::Quark | SyncProvider::Weiyun
    ));
    let saved = stored_provider == Some(provider);
    if provider.uses_token_credential() {
        d.set_sync_token_placeholder(
            if saved {
                "已保存，留空沿用"
            } else {
                token_placeholder
            }
            .into(),
        );
        d.set_sync_password_placeholder("".into());
    } else {
        d.set_sync_password_placeholder(
            if saved {
                "已保存，留空沿用"
            } else {
                "密码"
            }
            .into(),
        );
        d.set_sync_token_placeholder(token_placeholder.into());
    }
}

fn provider_meta(
    provider: SyncProvider,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match provider {
        SyncProvider::WebDav => (
            "https://dav.example.com/echo",
            "",
            "标准 WebDAV 需要服务器支持强 ETag 与条件写入；所有设备填写同一个 HTTPS 目录。",
            "",
        ),
        SyncProvider::WebDavCompat => (
            "https://dav.example.com/echo",
            "",
            "兼容模式适用于不提供强 ETag 的服务；每台设备写自己的轮换快照，所有设备需使用同一模式。",
            "",
        ),
        SyncProvider::Ali => (
            "",
            "粘贴阿里云盘 Token JSON",
            "点击「在默认浏览器中登录」打开阿里云盘登录页；登录后复制包含 access_token / refresh_token 的 Token JSON 粘贴到这里。",
            "https://www.alipan.com/sign/in",
        ),
        SyncProvider::Quark => (
            "",
            "粘贴夸克网盘 Token JSON",
            "点击「使用默认浏览器授权登录」，浏览器确认授权后自动填入夸克凭据；也可手动粘贴 Token JSON。",
            "https://pan.quark.cn",
        ),
        SyncProvider::Tianyi => (
            "",
            "粘贴天翼云盘 Token JSON",
            "点击「在默认浏览器中登录」打开天翼云盘 H5 登录页；登录后复制包含 access_token 的 JSON 粘贴到这里。",
            "https://cloud.189.cn",
        ),
        SyncProvider::Mobile139 => (
            "",
            "粘贴 Authorization（Basic ...）",
            "点击「在默认浏览器中登录」打开中国移动云盘网页；登录后复制 Authorization 的 Basic 值（或含 access_token 的 JSON）。",
            "https://yun.139.com/w/",
        ),
        SyncProvider::Weiyun => (
            "",
            "粘贴微云 API Key 或 MCP_TOKEN 文本",
            "点击「使用默认浏览器授权登录」，浏览器完成微云授权后自动获取 API Key；也可手动粘贴 API Key 或 MCP_TOKEN 文本。",
            "https://www.weiyun.com/authorize",
        ),
        SyncProvider::Ftp => (
            "ftp://host:21/Echo/",
            "",
            "使用被动模式与二进制传输；FTP 为明文协议，建议仅在可信网络使用。",
            "",
        ),
        SyncProvider::Ftps => (
            "ftps://host:21/Echo/",
            "",
            "FTPS 会加密控制与数据连接并验证服务器证书；隐式模式默认端口 990。",
            "",
        ),
        SyncProvider::Smb => (
            "smb://NAS/Share/Echo/",
            "",
            "使用 Windows 原生 SMB 共享访问；地址需包含共享名以及共享下的同步目录。",
            "",
        ),
    }
}

fn load_fields(ui: &AppWindow, ctx: &AppCtx, state: &SyncState) {
    reset_browser_login(ui, state);
    let sync = ctx.config().sync.clone();
    let d = ui.global::<SettingsData>();
    d.set_sync_endpoint(sync.endpoint.clone().into());
    d.set_sync_directory(sync.directory.clone().into());
    d.set_sync_domain(sync.domain.clone().into());
    d.set_sync_implicit_ftps(sync.implicit_ftps);
    d.set_sync_insecure(sync.allow_insecure_tls);
    d.set_sync_configured(sync.is_configured());
    d.set_sync_enabled(sync.enabled && sync.is_configured());
    d.set_sync_auto(sync.enabled && sync.is_configured() && sync.auto_sync);
    d.set_sync_summary(sync.target_summary().into());
    d.set_sync_editing(false);

    let stored = echo_sync::store::load_credentials().ok().flatten();
    let stored_provider = if sync.is_configured() {
        Some(sync.provider)
    } else {
        None
    };
    *state.stored.lock().unwrap() = stored.as_ref().map(|creds| StoredCredentials {
        provider: stored_provider,
        creds: creds.clone(),
    });
    apply_provider_meta(ui, sync.provider, stored_provider);
    d.set_sync_provider_index(sync.provider.index() as i32);
    if !sync.is_configured() {
        d.set_sync_provider_name("请选择".into());
    }

    if sync.provider.uses_token_credential() {
        d.set_sync_username("".into());
        d.set_sync_password("".into());
        d.set_sync_token("".into());
    } else {
        let matches = stored
            .as_ref()
            .filter(|_| stored_provider == Some(sync.provider));
        d.set_sync_username(
            matches
                .map(|c| c.username.clone())
                .unwrap_or_default()
                .into(),
        );
        d.set_sync_password("".into());
        d.set_sync_token("".into());
    }
    state.preview.lock().unwrap().take();
    d.set_sync_preview_ok(false);
    d.set_sync_preview_text("".into());
    d.set_sync_provider_picker_open(false);
    refresh_snapshot_count(ui, ctx);
    apply_status(
        ui,
        sync.enabled && sync.is_configured(),
        sync.is_configured(),
        &ctx.config().record.time_zone(),
    );
}

fn gather(
    ui: &AppWindow,
    ctx: &AppCtx,
    state: &SyncState,
) -> Result<(SyncSettings, Credentials, String), String> {
    let d = ui.global::<SettingsData>();
    let provider = SyncProvider::from_index(d.get_sync_provider_index().max(0) as usize);
    let endpoint = d.get_sync_endpoint().trim().to_string();
    let directory = d.get_sync_directory().trim().to_string();
    let domain = d.get_sync_domain().trim().to_string();
    if provider.needs_endpoint() && endpoint.is_empty() {
        return Err(match provider {
            SyncProvider::WebDav | SyncProvider::WebDavCompat => {
                "请输入完整的 WebDAV 文件夹地址".into()
            }
            SyncProvider::Ftp | SyncProvider::Ftps => {
                "请输入完整的 FTP / FTPS 地址，例如 ftp://host/Echo/".into()
            }
            SyncProvider::Smb => "请输入 SMB 地址，例如 smb://NAS/共享名/Echo/".into(),
            _ => "请输入服务器地址".into(),
        });
    }
    if provider.needs_directory() && directory.is_empty() {
        return Err("请输入同步目录名称".into());
    }
    let stored = state.stored.lock().unwrap().clone();
    let applicable = stored
        .as_ref()
        .filter(|s| s.provider == Some(provider))
        .map(|s| s.creds.clone());
    let (username, password) = if provider.uses_token_credential() {
        let input = d.get_sync_token().trim().to_string();
        let password = if !input.is_empty() {
            input
        } else if let Some(saved) = applicable {
            saved.password
        } else {
            return Err("请填写登录凭据 / Token".into());
        };
        (String::new(), password)
    } else {
        let username = d.get_sync_username().trim().to_string();
        let input = d.get_sync_password().to_string();
        let password = if !input.is_empty() {
            input
        } else if let Some(saved) = applicable.as_ref().filter(|s| s.username == username) {
            saved.password.clone()
        } else {
            return Err("请输入密码".into());
        };
        (username, password)
    };
    let old = ctx.config().sync.clone();
    let mut draft = SyncSettings {
        enabled: old.enabled,
        provider,
        endpoint: endpoint.clone(),
        directory: directory.clone(),
        domain: if provider.is_smb() {
            domain
        } else {
            String::new()
        },
        implicit_ftps: provider == SyncProvider::Ftps && d.get_sync_implicit_ftps(),
        allow_insecure_tls: provider.is_webdav() && d.get_sync_insecure(),
        auto_sync: if old.is_configured() {
            old.auto_sync
        } else {
            true
        },
        profile: String::new(),
    };
    if old.is_configured() && old.target_key() == draft.target_key() {
        draft.profile = old.profile.clone();
    } else {
        draft.profile = echo_sync::new_id();
    }
    let creds = Credentials { username, password };
    let signature = sha256_hex(
        format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}",
            draft.provider.as_str(),
            draft.endpoint.trim(),
            draft.directory.trim(),
            draft.domain.trim(),
            draft.implicit_ftps,
            draft.allow_insecure_tls,
            draft.profile,
            creds.username,
            creds.password
        )
        .as_bytes(),
    );
    Ok((draft, creds, signature))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn apply_status(ui: &AppWindow, enabled: bool, configured: bool, tz: &dyn daytime::TimeZone) {
    let d = ui.global::<SettingsData>();
    d.set_sync_enabled(enabled);
    d.set_sync_configured(configured);
    if !enabled {
        d.set_sync_auto(false);
    }
    let st = echo_sync::service::current_status();
    let last = st.last_success.map(|ts| format_time(ts, tz));
    let text = if !enabled {
        "未启用多端同步".to_owned()
    } else {
        match st.phase.as_str() {
            "ok" | "error" => match last {
                Some(l) => format!("{} · 上次成功 {l}", st.message),
                None => st.message.clone(),
            },
            "syncing" => st.message.clone(),
            _ => match last {
                Some(l) => format!("等待同步 · 上次成功 {l}"),
                None => "等待同步".to_owned(),
            },
        }
    };
    d.set_sync_status_text(text.into());
    d.set_sync_status_danger(enabled && st.phase == "error");
}

fn format_time(ts: i64, tz: &dyn daytime::TimeZone) -> String {
    let date = daytime::day_key(daytime::local_date(ts, tz));
    let secs = daytime::local_secs_of_day(ts, tz);
    format!("{date} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

fn snapshot_items(tz: &dyn daytime::TimeZone) -> Vec<SyncSnapshotItem> {
    echo_sync::service::list_snapshots()
        .unwrap_or_default()
        .into_iter()
        .map(|meta| SyncSnapshotItem {
            id: meta.id.into(),
            when: format_time(meta.created_at / 1000, tz).into(),
            summary: if meta.summary.is_empty() {
                meta.reason.into()
            } else {
                format!("{} · {}", meta.reason, meta.summary).into()
            },
        })
        .collect()
}

fn refresh_snapshot_count(ui: &AppWindow, _ctx: &AppCtx) {
    let count = echo_sync::service::list_snapshots()
        .map(|m| m.len())
        .unwrap_or(0);
    ui.global::<SettingsData>()
        .set_sync_snapshot_count(count as i32);
}

fn snapshot_when(id: &str, tz: &dyn daytime::TimeZone) -> Option<String> {
    echo_sync::service::list_snapshots()
        .ok()?
        .into_iter()
        .find(|m| m.id == id)
        .map(|m| format_time(m.created_at / 1000, tz))
}

/// 保存操作在后台线程完成后，用 Slint 定时器回到界面线程处理结果。
fn poll_save_result(
    weak: slint::Weak<AppWindow>,
    ctx: std::rc::Rc<AppCtx>,
    state: SyncState,
    rx: std::sync::mpsc::Receiver<Result<Credentials, String>>,
    draft: SyncSettings,
) {
    use std::sync::mpsc::TryRecvError;
    let Some(ui) = weak.upgrade() else { return };
    match rx.try_recv() {
        Ok(result) => {
            let d = ui.global::<SettingsData>();
            d.set_sync_busy(false);
            match result {
                Ok(creds) => {
                    if !ctx.update_config(|cfg| cfg.sync = draft.clone()) {
                        d.set_sync_preview_ok(false);
                        d.set_sync_preview_text("保存配置失败，请检查数据目录写入权限。".into());
                        return;
                    }
                    *state.stored.lock().unwrap() = Some(StoredCredentials {
                        provider: Some(draft.provider),
                        creds,
                    });
                    d.set_sync_editing(false);
                    d.set_sync_configured(true);
                    d.set_sync_enabled(true);
                    d.set_sync_provider_name(draft.provider.label().into());
                    d.set_sync_summary(draft.target_summary().into());
                    d.set_sync_auto(draft.auto_sync);
                    d.set_sync_password("".into());
                    d.set_sync_token("".into());
                    if draft.provider.uses_token_credential() {
                        d.set_sync_token_placeholder("已保存，留空沿用".into());
                    } else {
                        d.set_sync_password_placeholder("已保存，留空沿用".into());
                    }
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text("已保存并启用多端同步，正在后台同步…".into());
                    let tz = ctx.config().record.time_zone();
                    apply_status(&ui, true, true, &tz);
                    refresh_snapshot_count(&ui, &ctx);
                    ctx.pipe.enqueue(|pipe| {
                        if let Err(e) = request(pipe, &Request::SyncNow, DEFAULT_TIMEOUT) {
                            echo_core::log_warn!("通知后台同步失败：{e}");
                        }
                    });
                    schedule_status_refresh(ui.as_weak(), tz);
                }
                Err(e) => {
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text(e.into());
                }
            }
        }
        Err(TryRecvError::Empty) => {
            let weak2 = weak.clone();
            slint::Timer::single_shot(Duration::from_millis(80), move || {
                poll_save_result(weak2, ctx, state, rx, draft);
            });
        }
        Err(TryRecvError::Disconnected) => {
            let d = ui.global::<SettingsData>();
            d.set_sync_busy(false);
            d.set_sync_preview_ok(false);
            d.set_sync_preview_text("保存同步设置失败，请重试。".into());
        }
    }
}

fn poll_rollback_result(
    weak: slint::Weak<AppWindow>,
    ctx: std::rc::Rc<AppCtx>,
    state: SyncState,
    rx: std::sync::mpsc::Receiver<Result<echo_sync::snapshots::RollbackReport, String>>,
) {
    use std::sync::mpsc::TryRecvError;
    let Some(ui) = weak.upgrade() else { return };
    match rx.try_recv() {
        Ok(result) => {
            let d = ui.global::<SettingsData>();
            d.set_sync_rollback_busy(false);
            d.set_confirm_sync_rollback(false);
            *state.rollback_id.lock().unwrap() = None;
            match result {
                Ok(report) => {
                    if ctx.reload_config_from_disk() {
                        crate::theme::apply(&ui, &ctx.config().appearance);
                        crate::pages::settings::load_from_config(&ui, &ctx);
                    }
                    load_fields(&ui, &ctx, &state);
                    let tz = ctx.config().record.time_zone();
                    let when = format_time(report.created_at / 1000, &tz);
                    d.set_sync_status_text(format!("已回滚到 {when} 的快照").into());
                    d.set_sync_status_danger(false);
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text(
                        format!("已回滚到 {when} 的快照，本机数据与设置已恢复。").into(),
                    );
                    d.set_sync_snapshots_open(false);
                    refresh_snapshot_count(&ui, &ctx);
                    ctx.pipe.enqueue(|pipe| {
                        let _ = request(pipe, &Request::ReloadConfig, DEFAULT_TIMEOUT);
                        let _ = request(pipe, &Request::SyncNow, DEFAULT_TIMEOUT);
                    });
                }
                Err(e) => {
                    d.set_sync_status_text(format!("回滚失败：{e}").into());
                    d.set_sync_status_danger(true);
                }
            }
        }
        Err(TryRecvError::Empty) => {
            let weak2 = weak.clone();
            slint::Timer::single_shot(Duration::from_millis(80), move || {
                poll_rollback_result(weak2, ctx, state, rx);
            });
        }
        Err(TryRecvError::Disconnected) => {
            let d = ui.global::<SettingsData>();
            d.set_sync_rollback_busy(false);
            d.set_confirm_sync_rollback(false);
            d.set_sync_status_text("回滚失败，请重试。".into());
            d.set_sync_status_danger(true);
        }
    }
}

fn open_in_browser(url: &str) -> bool {
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return false;
    }
    std::process::Command::new("explorer.exe")
        .arg(url)
        .spawn()
        .is_ok()
}

fn reset_browser_login(ui: &AppWindow, state: &SyncState) {
    if let Some(cancel) = state.login_cancel.lock().unwrap().take() {
        cancel.store(true, Ordering::Relaxed);
    }
    state.login_seq.fetch_add(1, Ordering::Relaxed);
    let d = ui.global::<SettingsData>();
    d.set_sync_login_busy(false);
    d.set_sync_login_text("".into());
}

fn start_browser_login(
    ui: &AppWindow,
    state: &SyncState,
    provider: SyncProvider,
    work_dir: String,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    *state.login_cancel.lock().unwrap() = Some(cancel.clone());
    let seq = state.login_seq.fetch_add(1, Ordering::Relaxed) + 1;
    let d = ui.global::<SettingsData>();
    d.set_sync_login_busy(true);
    d.set_sync_login_text("正在打开默认浏览器…".into());
    let (tx, rx) = std::sync::mpsc::channel::<LoginEvent>();
    let _ = std::thread::Builder::new()
        .name("echo-browser-login".into())
        .spawn(move || browser_login_flow(provider, work_dir, cancel, tx));
    poll_login_result(ui.as_weak(), state.clone(), rx, seq, provider);
}

fn browser_login_flow(
    provider: SyncProvider,
    work_dir: String,
    cancel: Arc<AtomicBool>,
    tx: std::sync::mpsc::Sender<LoginEvent>,
) {
    let result = (|| -> Result<Option<String>, String> {
        if provider == SyncProvider::Quark {
            let session =
                quark_agent::begin("Echo Windows", &work_dir).map_err(|e| e.to_string())?;
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if !open_in_browser(&session.url) {
                return Err("无法打开默认浏览器，请检查系统默认浏览器设置。".into());
            }
            let _ = tx.send(LoginEvent::Status(
                "已打开默认浏览器，请在浏览器中确认夸克授权…".into(),
            ));
            let token = wait_for_login_token(cancel, || quark_agent::poll(&session))?;
            match token {
                Some(token) => login::normalize_login_token(provider, &token)
                    .map(Some)
                    .map_err(|e| e.to_string()),
                None => Ok(None),
            }
        } else {
            let code = login::weiyun_login_code();
            let url = login::weiyun_login_url(&code);
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            if !open_in_browser(&url) {
                return Err("无法打开默认浏览器，请检查系统默认浏览器设置。".into());
            }
            let _ = tx.send(LoginEvent::Status(
                "已打开默认浏览器，请在浏览器中完成微云授权…".into(),
            ));
            let token = wait_for_login_token(cancel, || login::poll_weiyun_login(&code))?;
            match token {
                Some(token) => login::normalize_login_token(provider, &token)
                    .map(Some)
                    .map_err(|e| e.to_string()),
                None => Ok(None),
            }
        }
    })();
    let event = match result {
        Ok(Some(token)) => LoginEvent::Token(token),
        Ok(None) => LoginEvent::Cancelled,
        Err(error) => LoginEvent::Failed(error),
    };
    let _ = tx.send(event);
}

fn wait_for_login_token<F>(cancel: Arc<AtomicBool>, mut poll: F) -> Result<Option<String>, String>
where
    F: FnMut() -> echo_sync::Result<Option<String>>,
{
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut first = true;
    loop {
        let delay = if first { 1200 } else { 3000 };
        first = false;
        let until = Instant::now() + Duration::from_millis(delay);
        while Instant::now() < until {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if Instant::now() >= deadline {
            return Err("等待浏览器授权超时，请重新点击登录。".into());
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Ok(Some(token)) = poll() {
            return Ok(Some(token));
        }
    }
}

fn poll_login_result(
    weak: slint::Weak<AppWindow>,
    state: SyncState,
    rx: std::sync::mpsc::Receiver<LoginEvent>,
    seq: u64,
    provider: SyncProvider,
) {
    use std::sync::mpsc::TryRecvError;
    let Some(ui) = weak.upgrade() else { return };
    if seq != state.login_seq.load(Ordering::Relaxed) {
        return;
    }
    match rx.try_recv() {
        Ok(LoginEvent::Status(text)) => {
            ui.global::<SettingsData>().set_sync_login_text(text.into());
            reschedule_login(weak, state, rx, seq, provider);
        }
        Ok(LoginEvent::Token(token)) => {
            let d = ui.global::<SettingsData>();
            *state.login_cancel.lock().unwrap() = None;
            d.set_sync_login_busy(false);
            *state.stored.lock().unwrap() = Some(StoredCredentials {
                provider: Some(provider),
                creds: Credentials {
                    username: String::new(),
                    password: token,
                },
            });
            d.set_sync_token("".into());
            d.set_sync_password("".into());
            d.set_sync_token_placeholder("已通过浏览器授权，留空沿用".into());
            d.set_sync_login_text("浏览器授权成功，凭据已填入。".into());
            d.set_sync_preview_ok(false);
            d.set_sync_preview_text("正在连接存储服务并预览合并…".into());
            ui.global::<SettingsData>().invoke_sync_preview();
        }
        Ok(LoginEvent::Failed(error)) => {
            *state.login_cancel.lock().unwrap() = None;
            let d = ui.global::<SettingsData>();
            d.set_sync_login_busy(false);
            d.set_sync_login_text(format!("浏览器登录失败：{error}").into());
        }
        Ok(LoginEvent::Cancelled) => {
            *state.login_cancel.lock().unwrap() = None;
            let d = ui.global::<SettingsData>();
            d.set_sync_login_busy(false);
            d.set_sync_login_text("已取消登录。".into());
        }
        Err(TryRecvError::Empty) => reschedule_login(weak, state, rx, seq, provider),
        Err(TryRecvError::Disconnected) => {
            *state.login_cancel.lock().unwrap() = None;
            let d = ui.global::<SettingsData>();
            d.set_sync_login_busy(false);
            d.set_sync_login_text("浏览器登录流程意外中断，请重试。".into());
        }
    }
}

fn reschedule_login(
    weak: slint::Weak<AppWindow>,
    state: SyncState,
    rx: std::sync::mpsc::Receiver<LoginEvent>,
    seq: u64,
    provider: SyncProvider,
) {
    slint::Timer::single_shot(Duration::from_millis(120), move || {
        poll_login_result(weak, state, rx, seq, provider);
    });
}

/// 后台同步完成后刷新几次状态文字。
fn schedule_status_refresh(
    weak: slint::Weak<AppWindow>,
    tz: daytime::ConfiguredTz<daytime::SystemTz>,
) {
    let _ = std::thread::Builder::new()
        .name("echo-sync-status".into())
        .spawn(move || {
            let delays = [900u64, 1800, 3000];
            for delay in delays {
                std::thread::sleep(Duration::from_millis(delay));
                let w = weak.clone();
                let _ = w.upgrade_in_event_loop(move |ui| apply_status(&ui, true, true, &tz));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_login_rejects_non_http_urls() {
        assert!(!open_in_browser("file:///C:/temp/login.html"));
        assert!(!open_in_browser("javascript:alert(1)"));
        assert!(!open_in_browser("quark://open"));
    }

    #[test]
    fn browser_login_cancel_returns_none() {
        let cancel = Arc::new(AtomicBool::new(true));
        let result = wait_for_login_token(cancel, || Ok(None)).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn browser_login_polls_until_token() {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = wait_for_login_token(cancel, || Ok(Some("token".into()))).unwrap();
        assert_eq!(result.as_deref(), Some("token"));
    }
}
