//! 进程提权状态检测、跨完整性级别的内核对象安全描述符，以及以管理员身份重启。
//!
//! 如果用户选择以管理员身份运行 EchoDaemon，命名管道和单实例 Mutex 需要显式把安全描述符设为
//! 「当前用户可访问 + Medium 完整性标签」，这样标准权限的 `Echo.exe` 和 `--quit` 仍能正常通信。

use std::ffi::c_void;
use std::io;
use std::path::Path;

use windows_sys::Win32::Foundation::{FALSE, HANDLE, HWND, LocalFree};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SECURITY_ATTRIBUTES, SecurityImpersonation,
    TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenPrimary, TokenUser,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessWithTokenW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetShellWindow, GetWindowThreadProcessId, SW_SHOWNORMAL,
};

use crate::win::{OwnedHandle, from_wide, wide};

const SDDL_REVISION_1: u32 = 1;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
}

/// 当前 daemon 是否以管理员（提权）身份运行。
pub fn is_elevated() -> bool {
    let Some(token) = current_process_token() else {
        return false;
    };
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&raw mut elev).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    ok != 0 && elev.TokenIsElevated != 0
}

fn current_process_token() -> Option<OwnedHandle> {
    let mut token: HANDLE = std::ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    let h = OwnedHandle(token);
    (ok != 0 && h.is_valid()).then_some(h)
}

pub fn current_user_sid() -> Option<String> {
    let token = current_process_token()?;
    token_user_sid(token.0)
}

fn token_user_sid(token: HANDLE) -> Option<String> {
    let mut len = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    if len == 0 {
        return None;
    }
    let mut buf = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    let ok =
        unsafe { GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return None;
    }
    // SAFETY: GetTokenInformation(TokenUser) 在缓冲区开头写入 TOKEN_USER。
    let sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    if sid.is_null() {
        return None;
    }
    let mut str_ptr: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid, &mut str_ptr) } == 0 || str_ptr.is_null() {
        return None;
    }
    // SAFETY: ConvertSidToStringSidW 返回以 NUL 结尾的 UTF-16 字符串，用 LocalFree 释放。
    let s = unsafe {
        let mut n = 0usize;
        while *str_ptr.add(n) != 0 {
            n += 1;
        }
        let s = from_wide(std::slice::from_raw_parts(str_ptr, n));
        LocalFree(str_ptr.cast());
        s
    };
    (!s.is_empty()).then_some(s)
}

/// 持有通过 `ConvertStringSecurityDescriptorToSecurityDescriptorW` 分配的安全描述符。
pub struct SecurityAttrs {
    sd: *mut c_void,
    sa: SECURITY_ATTRIBUTES,
}

impl SecurityAttrs {
    /// 允许 SYSTEM、管理员组及当前用户完全访问，并将强制完整性标签设为 Medium，
    /// 使标准权限的 `Echo.exe` / `EchoDaemon.exe --quit` 能与提权后台通信，同时拦截其他用户和低完整性沙箱。
    pub fn current_user_medium() -> Option<Self> {
        let sid = current_user_sid()?;
        let sddl = wide(format!(
            "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})S:(ML;;NW;;;ME)"
        ));
        let mut sd: *mut c_void = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || sd.is_null() {
            return None;
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: FALSE,
        };
        Some(SecurityAttrs { sd, sa })
    }

    pub fn as_ptr(&self) -> *const SECURITY_ATTRIBUTES {
        &self.sa
    }
}

impl Drop for SecurityAttrs {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            unsafe { LocalFree(self.sd) };
        }
    }
}

/// 通过 UAC（`runas`）启动新的提权实例（带 `--replace` 自动接替当前实例）。
/// 如果用户在 UAC 弹窗点取消，返回 `false`，当前实例不受影响。
pub fn relaunch_elevated(hwnd: HWND) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let verb = wide("runas");
    let file = wide(exe);
    let Some(sid) = current_user_sid() else {
        return false;
    };
    let params = wide(format!("--replace {sid}"));
    let ret = unsafe {
        ShellExecuteW(
            hwnd,
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ptr(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    ret as usize > 32
}

/// 从桌面外壳进程（`explorer.exe`）复制一份标准权限主令牌（`TokenPrimary`），
/// 避免直接传 `TokenLinkedToken` 给 `CreateProcessWithTokenW` 触发 `ERROR_BAD_IMPERSONATION_LEVEL (1346)`。
fn shell_primary_token() -> io::Result<OwnedHandle> {
    let shell_hwnd = unsafe { GetShellWindow() };
    if shell_hwnd.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "未找到桌面外壳窗口",
        ));
    }
    let mut shell_pid = 0u32;
    unsafe { GetWindowThreadProcessId(shell_hwnd, &mut shell_pid) };
    if shell_pid == 0 {
        return Err(io::Error::last_os_error());
    }
    let proc =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, shell_pid) });
    if !proc.is_valid() {
        return Err(io::Error::last_os_error());
    }
    let mut shell_token: HANDLE = std::ptr::null_mut();
    if unsafe { OpenProcessToken(proc.0, TOKEN_DUPLICATE | TOKEN_QUERY, &mut shell_token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let shell_token = OwnedHandle(shell_token);
    // 仅当提权守护进程与交互式桌面外壳属于同一用户时才复用其令牌，避免跨账户环境错位与管道 ACL 拒绝。
    let self_sid = current_user_sid().ok_or_else(|| io::Error::other("无法获取当前进程 SID"))?;
    if token_user_sid(shell_token.0).as_deref() != Some(self_sid.as_str()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "桌面外壳与当前守护进程不属于同一用户，拒绝跨账户启动界面",
        ));
    }
    let mut primary: HANDLE = std::ptr::null_mut();
    // `CreateProcessWithTokenW` 经由 Secondary Logon (seclogon) 服务创建进程，
    // 内部必须具备 `TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID` 句柄权限，否则报 ERROR_ACCESS_DENIED (5)。
    // `DuplicateTokenEx` 授予该句柄掩码本身不需要 `SeTcbPrivilege`。
    let access = TOKEN_QUERY
        | TOKEN_DUPLICATE
        | TOKEN_ASSIGN_PRIMARY
        | TOKEN_ADJUST_DEFAULT
        | TOKEN_ADJUST_SESSIONID;
    if unsafe {
        DuplicateTokenEx(
            shell_token.0,
            access,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedHandle(primary))
}

/// 仅后台需要管理员权限。界面、仪式卡片和更新程序使用同一用户的普通令牌。
pub fn spawn_ui(exe: &Path, args: &[&str]) -> io::Result<()> {
    if !is_elevated() {
        return std::process::Command::new(exe)
            .args(args)
            .spawn()
            .map(|_| ());
    }

    let primary = shell_primary_token()?;
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut child = PROCESS_INFORMATION::default();
    // 参数仅包含内部开关、卡片类型、日期和成就 ID。完整路径单独传递。
    let cmd_str = if args.is_empty() {
        format!("\"{}\"", exe.display())
    } else {
        format!("\"{}\" {}", exe.display(), args.join(" "))
    };
    let mut command = wide(cmd_str);
    if unsafe {
        CreateProcessWithTokenW(
            primary.0,
            0,
            wide(exe).as_ptr(),
            command.as_mut_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut child,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    drop(OwnedHandle(child.hThread));
    drop(OwnedHandle(child.hProcess));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_medium_security_attrs_for_current_user() {
        let sid = current_user_sid().expect("能取到当前用户 SID");
        assert!(sid.starts_with("S-1-"));
        let sa = SecurityAttrs::current_user_medium().expect("能生成跨完整性安全描述符");
        assert!(!sa.as_ptr().is_null());
    }
}
