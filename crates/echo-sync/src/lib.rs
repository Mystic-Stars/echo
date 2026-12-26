//! Echo 多端同步：因果合并文档、可移植快照、WebDAV 传输与后台同步服务。
//!
//! 多端同步核心设计：
//! - 每个实体是一条因果多值寄存器（[`document::SyncDocument`]），并发修改保留多值，删除优先；
//! - 兼容模式为每台设备写自己的 `a` / `b` 轮换快照（[`document::SyncSlot`]）；
//! - 标准 WebDAV 模式用公开快照 `echo-sync.json` + 条件写入合并日志 `echo-webdav-state.json`；
//! - 所有网络读写经 WinHTTP，凭据用 Windows DPAPI 保存在本机。
//!
//! 隐私边界：只同步每日使用汇总、成就和部分外观 / 提醒设置；不上传应用路径、窗口标题、
//! 按键内容或顺序、原始分钟明细。

pub mod cloud_http;
pub mod document;
pub mod error;
pub mod exchange;
pub mod json;
pub mod login;
pub mod providers;
pub mod service;
pub mod snapshot;
pub mod snapshots;
pub mod store;
pub mod webdav;

pub use error::{Result, SyncError};
pub use json::new_id;

/// 本机状态 / 凭据文件所在目录名（位于 Echo 数据目录下）。
pub const SYNC_DIR: &str = "sync";
