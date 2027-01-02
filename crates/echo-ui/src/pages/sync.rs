//! 设置页「多端同步」分组：渠道选择、配置预览与保存、立即同步、同步前快照与回滚。
//!
//! 网络请求、快照读写都在后台线程调用 `echo_sync::service`（与 daemon 共用跨进程互斥锁）。
//! 界面保留当前桌面端设置行样式；只有需要写 `AppCtx` / 主题时回到界面线程执行。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use echo_core::config::{Sync as SyncSettings, SyncProvider};
use echo_core::daytime;
use echo_core::ipc::{Request, Response};
use echo_sync::encryption::SyncKey;
use echo_sync::login;
use echo_sync::store::Credentials;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::app::AppCtx;
use crate::ipc_client::{DEFAULT_TIMEOUT, request};
use crate::{AppWindow, SyncData, SyncOption, SyncSnapshotItem};

#[derive(Clone)]
struct PreviewToken {
    draft: SyncSettings,
    credentials: Credentials,
    key: Option<SyncKey>,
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

mod browser;
mod recovery;
use browser::{open_in_browser, reset_browser_login, start_browser_login};

pub fn setup(ui: &AppWindow, ctx: &std::rc::Rc<AppCtx>, state: &SyncState) {
    recovery::setup(ui);
    let (cloud, servers): (Vec<_>, Vec<_>) = SyncProvider::ALL
        .into_iter()
        .partition(|p| p.uses_token_credential());
    let options = |services: Vec<SyncProvider>| {
        ModelRc::new(VecModel::from(
            services
                .into_iter()
                .map(|p| SyncOption {
                    index: p.index() as i32,
                    key: p.as_str().into(),
                    name: p.label().into(),
                })
                .collect::<Vec<_>>(),
        ))
    };
    let data = ui.global::<SyncData>();
    data.set_sync_cloud_options(options(cloud));
    data.set_sync_server_options(options(servers));
    load_fields(ui, ctx, state);

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_preview(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SyncData>().get_sync_busy() {
                return;
            }
            let (draft, creds, key) = match gather(&ui, &c, &s) {
                Ok(v) => v,
                Err(e) => {
                    let d = ui.global::<SyncData>();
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
                let d = ui.global::<SyncData>();
                d.set_sync_busy(true);
                d.set_sync_preview_ok(false);
                d.set_sync_preview_text("正在连接存储服务并预览合并…".into());
            }
            let weak2 = ui.as_weak();
            let s2 = s.clone();
            let _ = std::thread::Builder::new()
                .name("echo-sync-preview".into())
                .spawn(move || {
                    let result =
                        echo_sync::service::preview(&cfg, &draft, &creds, key.as_ref(), now);
                    let _ = weak2.upgrade_in_event_loop(move |ui| {
                        if seq != s2.seq.load(Ordering::Relaxed) {
                            return;
                        }
                        let d = ui.global::<SyncData>();
                        d.set_sync_busy(false);
                        match result {
                            Ok(p) => {
                                d.set_sync_preview_ok(true);
                                d.set_sync_preview_text(p.summary.clone().into());
                                *s2.preview.lock().unwrap() = Some(PreviewToken {
                                    draft: draft.clone(),
                                    credentials: p.updated_credentials.clone().unwrap_or(creds),
                                    key,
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
            if ui.global::<SyncData>().get_sync_busy() {
                return;
            }
            let (mut draft, creds, key) = match gather(&ui, &c, &s) {
                Ok(v) => v,
                Err(e) => {
                    let d = ui.global::<SyncData>();
                    d.set_sync_preview_ok(false);
                    d.set_sync_preview_text(e.into());
                    return;
                }
            };
            let token = s.preview.lock().unwrap().clone();
            let Some(token) =
                token.filter(|t| t.draft == draft && t.credentials == creds && t.key == key)
            else {
                let d = ui.global::<SyncData>();
                d.set_sync_preview_ok(false);
                d.set_sync_preview_text("请先点击「预览合并」，确认结果后再保存启用。".into());
                return;
            };
            let d = ui.global::<SyncData>();
            if draft.end_to_end && d.get_key_generated() && !d.get_key_backed_up() {
                d.set_key_feedback("请先备份恢复密钥，再确认保存。".into());
                return;
            }
            draft.enabled = true;
            let cfg = c.config().clone();
            let now = crate::clock::real_now();
            s.preview.lock().unwrap().take();
            {
                let d = ui.global::<SyncData>();
                d.set_sync_busy(true);
                d.set_sync_preview_text("正在确认云端状态并保存…".into());
            }
            let (tx, rx) = std::sync::mpsc::channel::<Result<Credentials, String>>();
            let (draft2, creds2) = (draft.clone(), creds.clone());
            let _ = std::thread::Builder::new()
                .name("echo-sync-save".into())
                .spawn(move || {
                    let result = (|| -> Result<Credentials, String> {
                        let again =
                            echo_sync::service::preview(&cfg, &draft2, &creds2, key.as_ref(), now)
                                .map_err(|e| e.to_string())?;
                        if again.revision != token.revision {
                            return Err("同步数据已变化，请重新点击「预览合并」后再保存。".into());
                        }
                        let final_creds = again.updated_credentials.unwrap_or(creds2);
                        echo_sync::service::save_settings(
                            &cfg,
                            &draft2,
                            &final_creds,
                            key.as_ref(),
                        )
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
            let d = ui.global::<SyncData>();
            if !sync.enabled || !sync.is_configured() {
                d.set_sync_status_text("请先保存并启用多端同步".into());
                d.set_sync_status_danger(true);
                return;
            }
            d.set_sync_status_text("正在同步…".into());
            d.set_sync_status_danger(false);
            request_sync(&ui, &c);
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_auto_toggled(move |on| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
            if !d.get_sync_enabled() {
                d.set_sync_auto(false);
                return;
            }
            d.set_sync_auto(on);
            if !c.update_config(|cfg| cfg.sync.auto_sync = on) {
                d.set_sync_auto(!on);
                d.set_sync_status_text("自动同步设置未保存，请检查数据目录写入权限。".into());
                d.set_sync_status_danger(true);
            }
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_disable(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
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
        let weak = ui.as_weak();
        data.on_sync_open_provider_picker(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
            if d.get_sync_busy() {
                return;
            }
            // 未配置时渠道列表不预选任何服务商
            d.set_sync_provider_picker_open(true);
        });
    }

    {
        let (weak, s, c) = (ui.as_weak(), state.clone(), ctx.clone());
        data.on_sync_configure_provider(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
            if d.get_sync_busy() {
                d.set_sync_provider_picker_open(false);
                return;
            }
            reset_browser_login(&ui, &s);
            let provider = SyncProvider::from_index(index.max(0) as usize);
            let saved = &c.config().sync;
            reset_key(&ui, saved.end_to_end);
            if saved.end_to_end
                && saved.provider == provider
                && let Ok(Some((_, Some(key)))) = echo_sync::store::load_credentials(saved)
            {
                d.set_recovery_key(key.recovery_code().as_str().into());
            }
            if provider.index() as i32 != d.get_sync_provider_index() {
                d.set_sync_endpoint("".into());
                d.set_sync_username("".into());
                d.set_sync_password("".into());
                d.set_sync_token("".into());
                d.set_sync_domain("".into());
                d.set_sync_insecure(false);
                d.set_sync_implicit_ftps(false);
            }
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
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_back_to_picker(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SyncData>().get_sync_busy() {
                return;
            }
            reset_browser_login(&ui, &s);
            load_fields(&ui, &c, &s);
            ui.global::<SyncData>().set_sync_provider_picker_open(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_cancel_edit(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SyncData>().get_sync_busy() {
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
            let d = ui.global::<SyncData>();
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
                    None => return,
                };
                if open_in_browser(&url) {
                    d.set_sync_login_text("已打开官网登录页。请将凭据粘贴到上方输入框。".into());
                } else {
                    d.set_sync_login_text(
                        "无法打开默认浏览器，请手动访问官方登录页并粘贴凭据。".into(),
                    );
                }
            }
        });
    }

    {
        let (weak, c) = (ui.as_weak(), ctx.clone());
        data.on_sync_open_snapshots(move || {
            let Some(ui) = weak.upgrade() else { return };
            if ui.global::<SyncData>().get_sync_busy() {
                return;
            }
            let tz = c.config().record.time_zone();
            let items = snapshot_items(&tz);
            let d = ui.global::<SyncData>();
            d.set_sync_snapshot_count(items.len() as i32);
            d.set_sync_snapshots(ModelRc::new(VecModel::from(items)));
            d.set_sync_snapshots_open(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_rollback_request(move |id| {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
            if d.get_sync_rollback_busy() {
                return;
            }
            let id_text = id.to_string();
            *s.rollback_id.lock().unwrap() = Some(id_text.clone());
            let tz = c.config().record.time_zone();
            let when = snapshot_when(&id_text, &tz).unwrap_or_else(|| "所选".into());
            let message = format!(
                "将恢复 {when} 的偏好设置、成就和其他设备的记录。本机记录规则和同步账号保留。下次同步时会提交恢复后的偏好设置。"
            );
            d.set_sync_rollback_message(message.into());
            d.set_confirm_sync_rollback(true);
        });
    }

    {
        let (weak, c, s) = (ui.as_weak(), ctx.clone(), state.clone());
        data.on_sync_confirm_rollback(move || {
            let Some(ui) = weak.upgrade() else { return };
            let d = ui.global::<SyncData>();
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
    let d = ui.global::<SyncData>();
    let (endpoint_placeholder, token_placeholder, help) = provider_meta(provider);
    d.set_sync_provider_name(provider.label().into());
    d.set_sync_provider_needs_endpoint(provider.needs_endpoint());
    d.set_sync_provider_needs_directory(provider.needs_directory());
    d.set_sync_provider_uses_token(provider.uses_token_credential());
    d.set_sync_provider_is_webdav(provider.is_webdav());
    d.set_sync_provider_is_ftps(provider == SyncProvider::Ftps);
    d.set_sync_provider_is_smb(provider.is_smb());
    d.set_sync_endpoint_placeholder(endpoint_placeholder.into());
    d.set_sync_provider_help(help.into());
    d.set_sync_provider_key(provider.as_str().into());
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

fn provider_meta(provider: SyncProvider) -> (&'static str, &'static str, &'static str) {
    match provider {
        SyncProvider::WebDav => (
            "https://dav.example.com/echo",
            "",
            "标准 WebDAV 需要服务器支持强 ETag 与条件写入；所有设备填写同一个 HTTPS 目录。",
        ),
        SyncProvider::WebDavCompat => (
            "https://dav.example.com/echo",
            "",
            "兼容模式适用于不提供强 ETag 的服务；每台设备写自己的轮换快照，所有设备需使用同一模式。",
        ),
        SyncProvider::Ali => (
            "",
            "粘贴阿里云盘 Token JSON",
            "请粘贴包含 access_token 和 refresh_token 的 JSON。登录网页不会自动传回凭据。",
        ),
        SyncProvider::Quark => (
            "",
            "粘贴夸克网盘 Token JSON",
            "在浏览器中确认后，登录凭据会自动填入。",
        ),
        SyncProvider::Tianyi => (
            "",
            "粘贴天翼云盘 Token JSON",
            "请粘贴包含 access_token 的 JSON，令牌到期后需重新填写。",
        ),
        SyncProvider::Mobile139 => (
            "",
            "粘贴 Authorization（Basic ...）",
            "支持 Authorization 的 Basic 值或含 access_token 的 JSON。",
        ),
        SyncProvider::Weiyun => (
            "",
            "粘贴微云 API Key 或 MCP_TOKEN 文本",
            "在浏览器中确认后会自动填入凭据，也可手动粘贴 API Key 或 MCP_TOKEN。",
        ),
        SyncProvider::Ftp => (
            "ftp://host:21/Echo/",
            "",
            "FTP 会明文传输账号、密码和记录。请优先使用 FTPS。",
        ),
        SyncProvider::Ftps => (
            "ftps://host:21/Echo/",
            "",
            "FTPS 会加密控制与数据连接并验证服务器证书；隐式模式默认端口 990。",
        ),
        SyncProvider::Smb => (
            "smb://NAS/Share/Echo/",
            "",
            "地址需包含共享名和目录。使用当前 Windows 账号时，用户名和密码可留空。",
        ),
    }
}

fn reset_key(ui: &AppWindow, enabled: bool) {
    let d = ui.global::<SyncData>();
    d.set_encrypt_draft(enabled);
    d.set_recovery_key("".into());
    d.set_key_feedback("".into());
    d.set_key_generated(false);
    d.set_key_backed_up(false);
}

fn load_fields(ui: &AppWindow, ctx: &AppCtx, state: &SyncState) {
    reset_browser_login(ui, state);
    let sync = ctx.config().sync.clone();
    let d = ui.global::<SyncData>();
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
    reset_key(ui, sync.end_to_end);
    d.set_sync_encrypted(sync.end_to_end);
    let stored = echo_sync::store::load_credentials(&sync)
        .ok()
        .flatten()
        .map(|(c, _)| c);
    d.set_key_missing(sync.end_to_end && stored.is_none());
    let stored_provider = if stored.is_some() {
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
) -> Result<(SyncSettings, Credentials, Option<SyncKey>), String> {
    let d = ui.global::<SyncData>();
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
    let old = ctx.config().sync.clone();
    let mut draft = SyncSettings {
        provider,
        endpoint: if provider.needs_endpoint() {
            endpoint
        } else {
            String::new()
        },
        directory: if provider.needs_directory() {
            directory
        } else {
            String::new()
        },
        domain: if provider.is_smb() {
            domain
        } else {
            String::new()
        },
        implicit_ftps: provider == SyncProvider::Ftps && d.get_sync_implicit_ftps(),
        allow_insecure_tls: provider.is_webdav() && d.get_sync_insecure(),
        auto_sync: old.auto_sync,
        end_to_end: d.get_encrypt_draft(),
        ..Default::default()
    };
    let same_target = old.is_configured() && old.target_key() == draft.target_key();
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
        } else if provider.is_smb() && username.is_empty() {
            String::new()
        } else if let Some(saved) = applicable
            .as_ref()
            .filter(|s| same_target && s.username == username)
        {
            saved.password.clone()
        } else {
            return Err("请输入密码".into());
        };
        (username, password)
    };
    let creds = Credentials { username, password };
    let preview = state.preview.lock().unwrap();
    draft.profile = profile_for(&draft, &old, preview.as_ref());
    let key = draft
        .end_to_end
        .then(|| SyncKey::parse(&d.get_recovery_key()).map_err(|e| e.to_string()))
        .transpose()?;
    Ok((draft, creds, key))
}

// 新目标只在预览时分配身份；保存时复用预览中的身份，再核对完整配置和凭据。
fn profile_for(draft: &SyncSettings, old: &SyncSettings, preview: Option<&PreviewToken>) -> String {
    let target = draft.target_key();
    if old.is_configured() && old.target_key() == target {
        return old.profile.clone();
    }
    preview
        .filter(|p| p.draft.target_key() == target)
        .map_or_else(echo_sync::new_id, |p| p.draft.profile.clone())
}

fn apply_status(
    ui: &AppWindow,
    enabled: bool,
    configured: bool,
    tz: &dyn daytime::TimeZone,
) -> bool {
    let d = ui.global::<SyncData>();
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
    enabled && st.phase == "syncing"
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
    ui.global::<SyncData>()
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
            let d = ui.global::<SyncData>();
            d.set_sync_busy(false);
            match result {
                Ok(creds) => {
                    ctx.reload_config_from_disk();
                    ctx.pipe.enqueue(|pipe| {
                        let _ = request(pipe, &Request::ReloadConfig, DEFAULT_TIMEOUT);
                    });
                    *state.stored.lock().unwrap() = Some(StoredCredentials {
                        provider: Some(draft.provider),
                        creds,
                    });
                    d.set_sync_editing(false);
                    reset_key(&ui, draft.end_to_end);
                    d.set_sync_encrypted(draft.end_to_end);
                    d.set_key_missing(false);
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
                    request_sync(&ui, &ctx);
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
            let d = ui.global::<SyncData>();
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
            let d = ui.global::<SyncData>();
            d.set_sync_rollback_busy(false);
            d.set_confirm_sync_rollback(false);
            *state.rollback_id.lock().unwrap() = None;
            match result {
                Ok(report) => {
                    ctx.release_database();
                    if ctx.reload_config_from_disk() {
                        crate::theme::apply(&ui, &ctx.config().appearance);
                        crate::pages::settings::load_from_config(&ui, &ctx);
                    } else {
                        crate::pages::gamepad::refresh_visibility(&ui, &ctx);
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
            let d = ui.global::<SyncData>();
            d.set_sync_rollback_busy(false);
            d.set_confirm_sync_rollback(false);
            d.set_sync_status_text("回滚失败，请重试。".into());
            d.set_sync_status_danger(true);
        }
    }
}

fn request_sync(ui: &AppWindow, ctx: &AppCtx) {
    let weak = ui.as_weak();
    let tz = ctx.config().record.time_zone();
    ctx.pipe.enqueue(move |pipe| {
        let result = request(pipe, &Request::SyncNow, DEFAULT_TIMEOUT);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let data = ui.global::<SyncData>();
            if !data.get_sync_enabled() {
                return;
            }
            if !matches!(result, Ok(Response::Ok)) {
                data.set_sync_status_text("后台未接收同步请求，请启动后台后重试。".into());
                data.set_sync_status_danger(true);
                return;
            }
            refresh_after_sync(ui.as_weak(), tz);
        });
    });
}

fn refresh_after_sync(weak: slint::Weak<AppWindow>, tz: daytime::ConfiguredTz<daytime::SystemTz>) {
    slint::Timer::single_shot(Duration::from_secs(1), move || {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if !ui.global::<SyncData>().get_sync_enabled() {
            return;
        }
        if apply_status(&ui, true, true, &tz) {
            refresh_after_sync(weak, tz);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_a_new_target_reuses_the_preview_profile() {
        let old = SyncSettings::default();
        let mut draft = SyncSettings {
            endpoint: "https://example.test/echo".into(),
            ..Default::default()
        };
        draft.profile = profile_for(&draft, &old, None);
        let token = PreviewToken {
            draft: draft.clone(),
            key: None,
            credentials: Credentials {
                username: "alice".into(),
                password: "test".into(),
            },
            revision: String::new(),
        };
        assert_eq!(draft.profile, profile_for(&draft, &old, Some(&token)));
        draft.endpoint.push_str("-other");
        assert_ne!(draft.profile, profile_for(&draft, &old, Some(&token)));
    }
}
