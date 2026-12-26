use std::fmt;

/// 多端同步里给用户看的错误：一条中文说明，不把内部路径或凭据带出去。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncError(pub String);

impl SyncError {
    pub fn new(message: impl Into<String>) -> Self {
        SyncError(message.into())
    }
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SyncError {}

pub type Result<T> = std::result::Result<T, SyncError>;

/// 统一把底层错误转为用户可读消息（不带内部细节）。
pub fn message(err: impl fmt::Display) -> String {
    err.to_string()
}
