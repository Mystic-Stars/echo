//! UI 端的命名管道客户端：同步、一问一答、整体超时短。
//!
//! 协议见 `echo_core::ipc`（一行一个 JSON）。用 overlapped I/O + 事件等待，超时就 `CancelIoEx`，
//! 所以 daemon 卡住时也不会拖住调用方超过 `timeout`。daemon 没运行时 `CreateFileW` 立即失败
//! （`ERROR_FILE_NOT_FOUND`），调用方按「后台未运行」处理即可。
//!
//! 管道调用仍然是阻塞的：页面里周期性的请求请放到后台线程（见 `pages::home`）。

use std::io;
use std::time::{Duration, Instant};

use echo_core::ipc::{MAX_LINE_BYTES, Request, Response};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, FALSE, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE, INVALID_HANDLE_VALUE, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::window::wide;

/// 界面发请求的默认超时：足够本机管道往返，又不会让人感觉到卡。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(200);

/// 在读取所有汇总项期间持有快照，防止后台将刚取出的增量又写入数据库。
pub fn live_snapshot<'a>(
    db: Option<&'a echo_core::Db>,
    pipe: &str,
) -> (
    Option<impl Drop + 'a>,
    bool,
    Option<echo_core::ipc::LiveDelta>,
) {
    let fetch = || match request(pipe, &Request::GetLiveDelta, DEFAULT_TIMEOUT) {
        Ok(Response::LiveDelta(d)) => (true, Some(d)),
        Ok(_) => (true, None),
        // 超时或管道忙时状态未知，不应误判为离线并自动拉起第二个 daemon。
        Err(e) => (e.kind() != io::ErrorKind::NotFound, None),
    };
    let Some(db) = db else {
        let (running, delta) = fetch();
        return (None, running, delta);
    };
    match db.snapshot_with(fetch) {
        Ok((tx, pair)) => {
            let (running, mut delta) = pair.unwrap_or((true, None));
            if let Some(d) = &mut delta {
                // 设置页可能刚把某应用加入排除名单，旧增量不能重新显示它。
                let mut allowed = std::collections::HashMap::new();
                let mut visible = |id| {
                    *allowed.entry(id).or_insert_with(|| {
                        db.app(id).ok().flatten().is_some_and(|app| !app.excluded)
                    })
                };
                d.focus.retain(|f| visible(f.app_id));
                d.input.retain(|m| visible(m.app_id));
            }
            (Some(tx), running, delta)
        }
        Err(e) => {
            echo_core::log_warn!("读取统计快照失败：{e}");
            (None, false, None)
        }
    }
}

struct Handle(HANDLE);

impl Handle {
    fn valid(&self) -> bool {
        !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if self.valid() {
            // SAFETY: 句柄由 CreateFileW / CreateEventW 返回，只关闭一次
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "管道超时")
}

fn remaining(deadline: Instant) -> u32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .min(u32::MAX as u128) as u32
}

/// 向 `pipe_name` 发一个请求，等一行响应。整个过程（连接 + 写 + 读）不超过 `timeout`。
pub fn request(pipe_name: &str, req: &Request, timeout: Duration) -> io::Result<Response> {
    let deadline = Instant::now() + timeout;
    let name = wide(pipe_name);
    let pipe = loop {
        // SAFETY: name 以 0 结尾；其余参数按文档传入
        let h = Handle(unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        });
        if h.valid() {
            break h;
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(err);
        }
        let left = remaining(deadline);
        if left == 0 {
            return Err(timed_out());
        }
        // 所有实例都忙：等一个空出来（最多等到截止时间）
        // SAFETY: name 以 0 结尾
        unsafe { WaitNamedPipeW(name.as_ptr(), left.max(1)) };
    };

    // SAFETY: 无名手动重置事件
    let event = Handle(unsafe { CreateEventW(std::ptr::null(), TRUE, FALSE, std::ptr::null()) });
    if !event.valid() {
        return Err(io::Error::last_os_error());
    }

    let line = req.to_line().into_bytes();
    let mut written = 0usize;
    while written < line.len() {
        let rest = &line[written..];
        let n = overlapped(&pipe, &event, deadline, |ov| {
            // SAFETY: rest 在 I/O 完成（或取消完成）之前一直有效
            unsafe {
                WriteFile(
                    pipe.0,
                    rest.as_ptr(),
                    rest.len() as u32,
                    std::ptr::null_mut(),
                    ov,
                )
            }
        })?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "管道写入失败"));
        }
        written += n as usize;
    }

    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while !buf.contains(&b'\n') {
        let n = overlapped(&pipe, &event, deadline, |ov| {
            // SAFETY: chunk 在 I/O 完成（或取消完成）之前一直有效
            unsafe {
                ReadFile(
                    pipe.0,
                    chunk.as_mut_ptr(),
                    chunk.len() as u32,
                    std::ptr::null_mut(),
                    ov,
                )
            }
        })?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n as usize]);
        if buf.len() > MAX_LINE_BYTES {
            return Err(io::Error::other("响应过长"));
        }
    }
    let end = buf.iter().position(|&b| b == b'\n').unwrap_or(buf.len());
    Response::from_line(&String::from_utf8_lossy(&buf[..end]))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// 发起一次 overlapped I/O 并等它完成；超过 deadline 就取消并返回超时。
fn overlapped(
    pipe: &Handle,
    event: &Handle,
    deadline: Instant,
    start: impl FnOnce(*mut OVERLAPPED) -> i32,
) -> io::Result<u32> {
    // SAFETY: OVERLAPPED 是纯数据结构，全零是合法初值
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = event.0;
    let ok = start(&mut ov) != 0;
    // SAFETY: 紧跟在 I/O 调用之后读取
    if !ok && unsafe { GetLastError() } != ERROR_IO_PENDING {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: event 是有效的事件句柄
    if unsafe { WaitForSingleObject(event.0, remaining(deadline)) } != WAIT_OBJECT_0 {
        // SAFETY: 取消本次 I/O，并等取消完成，之后 ov / 缓冲区才能释放
        unsafe {
            CancelIoEx(pipe.0, &ov);
            let mut n = 0;
            GetOverlappedResult(pipe.0, &ov, &mut n, TRUE);
        }
        return Err(timed_out());
    }
    let mut n = 0u32;
    // SAFETY: I/O 已完成
    if unsafe { GetOverlappedResult(pipe.0, &ov, &mut n, FALSE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_pipe_fails_fast() {
        let start = Instant::now();
        let r = request(
            r"\\.\pipe\Echo.test-no-such-pipe-7f3a",
            &Request::Status,
            Duration::from_millis(200),
        );
        assert!(r.is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// 起一个最简单的同步管道服务端：读一行请求，回一行 LiveDelta。
    #[test]
    fn roundtrip_with_local_server() {
        use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
        use windows_sys::Win32::System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };

        let name = format!(r"\\.\pipe\Echo.test-roundtrip-{}", std::process::id());
        let wname = wide(&name);
        // SAFETY: 参数按文档传入；name 以 0 结尾
        let server = Handle(unsafe {
            CreateNamedPipeW(
                wname.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        });
        assert!(server.valid());
        let raw = server.0 as usize;
        let t = std::thread::spawn(move || {
            let h = raw as HANDLE;
            let mut buf = [0u8; 256];
            let mut n = 0u32;
            // SAFETY: 句柄在主线程 join 之前一直有效；同步 I/O
            unsafe {
                ConnectNamedPipe(h, std::ptr::null_mut());
                ReadFile(h, buf.as_mut_ptr(), 256, &mut n, std::ptr::null_mut());
            }
            let req = Request::from_line(&String::from_utf8_lossy(&buf[..n as usize])).unwrap();
            assert_eq!(req, Request::GetLiveDelta);
            let resp = Response::LiveDelta(echo_core::ipc::LiveDelta {
                now: 42,
                ..Default::default()
            })
            .to_line();
            let mut w = 0u32;
            // SAFETY: 同上
            unsafe {
                WriteFile(
                    h,
                    resp.as_ptr(),
                    resp.len() as u32,
                    &mut w,
                    std::ptr::null_mut(),
                );
            }
        });
        let r = request(&name, &Request::GetLiveDelta, Duration::from_secs(2)).unwrap();
        t.join().unwrap();
        match r {
            Response::LiveDelta(d) => assert_eq!(d.now, 42),
            other => panic!("意外的响应：{other:?}"),
        }
    }
}
