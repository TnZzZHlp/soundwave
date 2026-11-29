use std::{mem::size_of, path::Path};

use anyhow::Result;
use gpui::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, POINT, WPARAM},
        Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint},
        UI::WindowsAndMessaging::{
            HWND_TOPMOST, ICON_BIG, ICON_SMALL, MB_ICONERROR, MB_ICONINFORMATION, MB_OK,
            MessageBoxW, SW_HIDE, SW_RESTORE, SWP_SHOWWINDOW, SendMessageW, SetForegroundWindow,
            SetWindowPos, ShowWindow, WM_SETICON,
        },
    },
    core::{HSTRING, w},
};

use crate::icon::IconPair;

pub(super) fn hwnd(window: &Window) -> Result<HWND> {
    match HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow::anyhow!("无法获取 GPUI 窗口句柄：{error}"))?
        .as_raw()
    {
        RawWindowHandle::Win32(handle) => Ok(HWND(handle.hwnd.get() as *mut _)),
        _ => anyhow::bail!("GPUI 未创建 Windows 窗口"),
    }
}

pub(super) fn hide(window: &Window) {
    if let Ok(hwnd) = hwnd(window) {
        let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
    }
}

pub(super) fn show(window: &Window) {
    if let Ok(hwnd) = hwnd(window) {
        show_hwnd(hwnd);
    }
}

pub(super) fn show_hwnd(hwnd: HWND) {
    let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
}

pub(super) fn position_popup(window: &Window, anchor: POINT, width: f32, height: f32) {
    let Ok(hwnd) = hwnd(window) else {
        return;
    };
    let scale = window.scale_factor();
    let phys_w = (width * scale).round() as i32;
    let phys_h = (height * scale).round() as i32;
    let margin = (8.0 * scale).round() as i32;

    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor = unsafe { MonitorFromPoint(anchor, MONITOR_DEFAULTTONEAREST) };
    let (x, y) = if unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        let work = info.rcWork;
        let max_x = (work.right - phys_w - margin).max(work.left + margin);
        let x = (anchor.x - phys_w / 2).clamp(work.left + margin, max_x);
        let preferred_y = if anchor.y - phys_h - margin >= work.top {
            anchor.y - phys_h - margin
        } else {
            anchor.y + margin
        };
        let max_y = (work.bottom - phys_h - margin).max(work.top + margin);
        let y = preferred_y.clamp(work.top + margin, max_y);
        (x, y)
    } else {
        (anchor.x - phys_w, anchor.y - phys_h)
    };

    let _ = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            phys_w,
            phys_h,
            SWP_SHOWWINDOW,
        )
    };
    let _ = unsafe { SetForegroundWindow(hwnd) };
}

pub(super) fn set_hwnd_icons(hwnd: HWND, icons: &IconPair) {
    let _ = unsafe {
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(icons.small().0 as isize)),
        )
    };
    let _ = unsafe {
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(icons.large().0 as isize)),
        )
    };
}

pub(super) fn set_window_icons(window: &Window, icons: &IconPair) {
    if let Ok(hwnd) = hwnd(window) {
        set_hwnd_icons(hwnd, icons);
    }
}

pub(crate) fn show_startup_error(error: &str) {
    let text = HSTRING::from(format!("Soundwave 服务启动失败。\n\n{error}"));
    let _ = unsafe { MessageBoxW(None, &text, w!("Soundwave 服务端"), MB_OK | MB_ICONERROR) };
}

pub(crate) fn show_capture_complete(path: &Path) {
    let text = HSTRING::from(format!(
        "已保存 48 kHz 双声道 i16 小端 PCM 音频：\n{}",
        path.display()
    ));
    let _ = unsafe {
        MessageBoxW(
            None,
            &text,
            w!("Soundwave 服务端"),
            MB_OK | MB_ICONINFORMATION,
        )
    };
}
