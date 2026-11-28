use std::{cell::RefCell, mem::size_of, rc::Rc, sync::mpsc::SyncSender};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                NIM_SETVERSION, NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
                DestroyWindow, GetCursorPos, HICON, IDI_APPLICATION, LoadIconW, MF_SEPARATOR,
                MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW,
                SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
                WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
                WNDCLASSW, WS_OVERLAPPED,
            },
        },
    },
    core::{HSTRING, w},
};

use super::model::{Command, Page};
use crate::{audio::transmission::AudioTransmissionGate, icon::AppIcons};

const CALLBACK: u32 = WM_APP + 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;

struct State {
    sender: SyncSender<Command>,
    transmission: AudioTransmissionGate,
    icons: Option<(HICON, HICON)>,
    taskbar_created: u32,
    version_4: bool,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub(super) struct Tray {
    hwnd: HWND,
    _icons: Option<Rc<AppIcons>>,
}

impl Tray {
    pub fn new(
        sender: SyncSender<Command>,
        transmission: AudioTransmissionGate,
        icons: Option<Rc<AppIcons>>,
    ) -> Result<Self> {
        let instance: HINSTANCE = unsafe { GetModuleHandleW(None) }?.into();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("SoundwaveGpuiTray"),
            ..Default::default()
        };
        anyhow::ensure!(unsafe { RegisterClassW(&class) } != 0, "无法注册托盘窗口");
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("SoundwaveGpuiTray"),
                w!("Soundwave"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .context("无法创建托盘窗口")?;
        let icon_handles = icons.as_deref().map(|icons| {
            (
                icons.for_enabled(true).small(),
                icons.for_enabled(false).small(),
            )
        });
        let tray = Self {
            hwnd,
            _icons: icons,
        };
        STATE.with(|state| {
            *state.borrow_mut() = Some(State {
                sender,
                transmission,
                icons: icon_handles,
                taskbar_created: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
                version_4: false,
            })
        });
        add_icon(hwnd)?;
        Ok(tray)
    }

    pub fn sync_icon(&self, enabled: bool) {
        if let Err(error) = update_icon(self.hwnd, enabled) {
            tracing::warn!(%error, "could not update tray icon");
        }
    }
}

fn current_icon_and_tip(enabled: bool) -> Result<(HICON, &'static str)> {
    let custom = STATE.with(|state| {
        state.borrow().as_ref().and_then(|state| {
            state
                .icons
                .map(|(active, muted)| if enabled { active } else { muted })
        })
    });
    let icon = match custom {
        Some(icon) => icon,
        None => unsafe { LoadIconW(None, IDI_APPLICATION) }?,
    };
    let tip = if enabled {
        "Soundwave 服务端（音频已启用）：单击暂停音频"
    } else {
        "Soundwave 服务端（音频已暂停）：单击启用音频"
    };
    Ok((icon, tip))
}

fn fill_tip(data: &mut NOTIFYICONDATAW, tip: &str) {
    data.szTip.fill(0);
    for (slot, unit) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
        *slot = unit;
    }
}

fn add_icon(hwnd: HWND) -> Result<()> {
    let enabled = STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_none_or(|state| state.transmission.is_enabled())
    });
    let (icon, tip) = current_icon_and_tip(enabled)?;
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_SHOWTIP | NIF_TIP,
        uCallbackMessage: CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    fill_tip(&mut data, tip);
    anyhow::ensure!(
        unsafe { Shell_NotifyIconW(NIM_ADD, &data) }.as_bool(),
        "无法添加托盘图标"
    );
    data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
    let version_4 = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) }.as_bool();
    STATE.with(|state| {
        if let Some(state) = state.borrow_mut().as_mut() {
            state.version_4 = version_4;
        }
    });
    Ok(())
}

fn update_icon(hwnd: HWND, enabled: bool) -> Result<()> {
    let (icon, tip) = current_icon_and_tip(enabled)?;
    let mut data = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_SHOWTIP | NIF_TIP,
        hIcon: icon,
        ..Default::default()
    };
    fill_tip(&mut data, tip);
    anyhow::ensure!(
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) }.as_bool(),
        "无法更新托盘图标"
    );
    Ok(())
}

impl Drop for Tray {
    fn drop(&mut self) {
        let data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
        let _ = unsafe { DestroyWindow(self.hwnd) };
        STATE.with(|state| {
            state.borrow_mut().take();
        });
    }
}

fn send(command: Command) {
    STATE.with(|state| {
        if let Some(state) = state.borrow().as_ref() {
            let _ = state.sender.try_send(command);
        }
    });
}

fn menu(hwnd: HWND, anchor: Option<POINT>) -> Result<()> {
    let enabled = STATE.with(|state| {
        state
            .borrow()
            .as_ref()
            .is_some_and(|state| state.transmission.is_enabled())
    });
    let point = if let Some(anchor) = anchor {
        anchor
    } else {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }?;
        point
    };
    let toggle_label = if enabled {
        "暂停音频"
    } else {
        "启用音频"
    };
    let menu = unsafe { CreatePopupMenu() }?;
    let result = (|| -> Result<()> {
        for (id, label) in [
            (1, toggle_label),
            (2, "显示主窗口"),
            (3, "服务信息"),
            (4, "设置"),
        ] {
            unsafe { AppendMenuW(menu, MF_STRING, id, &HSTRING::from(label)) }?;
        }
        unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, w!("")) }?;
        unsafe { AppendMenuW(menu, MF_STRING, 5, w!("退出")) }?;
        let _ = unsafe { SetForegroundWindow(hwnd) };
        let id = unsafe {
            TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                hwnd,
                None,
            )
        }
        .0;
        let command = match id {
            1 => Some(Command::Toggle),
            2 => Some(Command::Show(Page::Receivers)),
            3 => Some(Command::Show(Page::Information)),
            4 => Some(Command::Show(Page::Settings)),
            5 => Some(Command::Exit),
            _ => None,
        };
        if let Some(command) = command {
            send(command);
        }
        Ok(())
    })();
    let _ = unsafe { DestroyMenu(menu) };
    let _ = unsafe { PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0)) };
    result
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if STATE.with(|s| {
        s.borrow()
            .as_ref()
            .is_some_and(|s| s.taskbar_created != 0 && message == s.taskbar_created)
    }) {
        if let Err(error) = add_icon(hwnd) {
            tracing::warn!(%error, "could not restore tray icon");
        }
        return LRESULT(0);
    }
    if message == CALLBACK {
        let version_4 =
            STATE.with(|state| state.borrow().as_ref().is_some_and(|state| state.version_4));
        match (version_4, lparam.0 as u32 & 0xffff) {
            (_, WM_LBUTTONUP) | (true, NIN_KEYSELECT) => send(Command::Toggle),
            (true, WM_CONTEXTMENU) | (false, WM_RBUTTONUP) => {
                let anchor = version_4.then_some(POINT {
                    x: i32::from(wparam.0 as i16),
                    y: i32::from((wparam.0 >> 16) as i16),
                });
                if let Err(error) = menu(hwnd, anchor) {
                    tracing::warn!(%error, "could not open tray menu");
                }
            }
            _ => {}
        }
        LRESULT(0)
    } else {
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }
}
