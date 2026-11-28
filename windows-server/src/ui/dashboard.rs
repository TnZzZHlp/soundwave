use std::{rc::Rc, sync::mpsc::Receiver, time::Duration};

use gpui::{prelude::*, *};
use qrcodegen::QrCode;
use windows::Win32::Foundation::HWND;

use super::{
    controls::SliderKind,
    model::{Command, Controller, Page},
    native, qr,
    tray::Tray,
};
use crate::icon::AppIcons;

#[derive(Clone, Copy)]
pub(super) struct Colors {
    pub background: Hsla,
    pub panel: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub border: Hsla,
    pub accent: Hsla,
    pub hover: Hsla,
}

impl Colors {
    fn for_window(window: &Window) -> Self {
        let dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        if dark {
            Self {
                background: rgb(0x17191d).into(),
                panel: rgb(0x22252b).into(),
                text: rgb(0xf1f3f5).into(),
                muted: rgb(0xaeb5c0).into(),
                border: rgb(0x3d424b).into(),
                accent: rgb(0x73b5ff).into(),
                hover: rgb(0x303640).into(),
            }
        } else {
            Self {
                background: rgb(0xf4f6f8).into(),
                panel: rgb(0xffffff).into(),
                text: rgb(0x1b2430).into(),
                muted: rgb(0x576373).into(),
                border: rgb(0xd7dde5).into(),
                accent: rgb(0x1769c2).into(),
                hover: rgb(0xe8f1fc).into(),
            }
        }
    }
}

pub(super) struct Dashboard {
    pub(super) controller: Controller,
    pub(super) calibration_window:
        Option<WindowHandle<super::calibration_window::CalibrationWindow>>,
    pub(super) icons: Option<Rc<AppIcons>>,
    main_hwnd: Option<HWND>,
    last_audio_enabled: bool,
    matrix: Result<QrCode, String>,
    pub colors: Colors,
    pub dragging: Option<SliderKind>,
    tray: Tray,
    _poll: Task<()>,
}

impl Dashboard {
    pub fn new(
        model: crate::application::state::ServerState,
        tray: Tray,
        icons: Option<Rc<AppIcons>>,
        receiver: Receiver<Command>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let matrix = model
            .info
            .pairing
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|candidates| qr::encode(&candidates.selected().uri));
        window.on_window_should_close(cx, |window, _| {
            native::hide(window);
            false
        });
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(100)).await;
                let result = this.update_in(cx, |this, window, cx| {
                    for command in receiver.try_iter().take(32) {
                        if matches!(command, Command::Show(_)) {
                            native::show(window);
                        }
                        this.dispatch(command, window, cx);
                    }
                    this.controller.refresh();
                    this.sync_icons(cx);
                    if this.controller.server.shutdown.is_cancelled() {
                        this.controller.server.calibration.cancel();
                        cx.quit();
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(result, Ok(true)) {
                    break;
                }
            }
        });
        let main_hwnd = native::hwnd(window).ok();
        let last_audio_enabled = model.transmission.is_enabled();
        Self {
            controller: Controller::new(model),
            calibration_window: None,
            icons,
            main_hwnd,
            last_audio_enabled,
            matrix,
            colors: Colors::for_window(window),
            dragging: None,
            tray,
            _poll: poll,
        }
    }

    fn sync_icons(&mut self, cx: &mut Context<Self>) {
        let enabled = self.controller.server.transmission.is_enabled();
        if enabled == self.last_audio_enabled {
            return;
        }
        self.last_audio_enabled = enabled;
        self.tray.sync_icon(enabled);
        if let Some(icons) = self.icons.clone() {
            let pair = icons.for_enabled(enabled);
            if let Some(hwnd) = self.main_hwnd {
                native::set_hwnd_icons(hwnd, pair);
            }
            if let Some(handle) = self.calibration_window {
                let _ = handle.update(cx, |_, cal_window, _| {
                    native::set_window_icons(cal_window, pair);
                });
            }
        }
    }

    pub(super) fn dispatch(
        &mut self,
        command: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &command {
            Command::CopyFingerprint => cx.write_to_clipboard(ClipboardItem::new_string(
                self.controller.server.info.fingerprint.clone(),
            )),
            Command::SelectPairing(index) => {
                if let Ok(candidates) = &mut self.controller.server.info.pairing
                    && let Some(pairing) = candidates.select(*index)
                {
                    self.matrix = qr::encode(&pairing.uri);
                    cx.notify();
                }
                return;
            }
            Command::CopyPairing => {
                if let Ok(candidates) = &self.controller.server.info.pairing {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        candidates.selected().uri.clone(),
                    ));
                }
                return;
            }
            Command::OpenCalibration => {
                self.open_calibration(cx);
                return;
            }
            Command::CloseCalibration => {
                self.controller.command(command);
                if !self.controller.view().editing {
                    self.calibration_window = None;
                    window.remove_window();
                }
                cx.notify();
                return;
            }
            Command::Calibrate if !native::confirm_calibration(window) => return,
            Command::Show(_) => self.dragging = None,
            _ => {}
        }
        self.controller.command(command);
        self.sync_icons(cx);
        cx.notify();
    }

    pub(super) fn panel(&self) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .bg(self.colors.panel)
            .border_1()
            .border_color(self.colors.border)
            .rounded_lg()
    }

    fn pairing(&self, cx: &Context<Self>) -> Div {
        let info = &self.controller.server.info;
        let mut panel = self
            .panel()
            .w(px(342.))
            .flex_shrink_0()
            .child(div().text_lg().child("配对手机"));
        let candidates = info.pairing.as_ref().ok();
        if let Some(candidates) = candidates.filter(|c| c.candidates().len() > 1) {
            let selected = candidates.selected().endpoint;
            panel = panel.child(
                div().flex().flex_wrap().gap_2().children(
                    candidates
                        .candidates()
                        .iter()
                        .enumerate()
                        .map(|(index, pairing)| {
                            self.button(
                                ("pairing-ip", index),
                                pairing.endpoint.ip().to_string(),
                                true,
                                Command::SelectPairing(index),
                                cx,
                            )
                            .when(pairing.endpoint == selected, |el| {
                                el.border_color(self.colors.accent)
                            })
                        }),
                ),
            );
        }
        panel = match &self.matrix {
            Ok(matrix) => panel.child(qr::render(matrix.clone())),
            Err(error) => panel.child(div().text_color(self.colors.muted).child(error.clone())),
        };
        if let Some(candidates) = candidates {
            panel = panel
                .child(candidates.selected().endpoint.to_string())
                .child(self.button(
                    "copy-pairing",
                    "复制配对链接",
                    true,
                    Command::CopyPairing,
                    cx,
                ));
        }
        panel.child(
            div()
                .text_sm()
                .text_color(self.colors.muted)
                .child("在 Audio Stream 中扫码，然后核对连接信息。"),
        )
    }

    fn receivers(&self, cx: &Context<Self>) -> Div {
        let c = &self.controller;
        let view = c.view();
        let profile = view.library.current();
        let devices = c
            .receivers
            .iter()
            .filter_map(|r| r.device.as_ref())
            .collect::<Vec<_>>();
        let available = profile.map_or_else(Vec::new, |p| p.available(&p.participating(&devices)));
        let busy = view.editing || c.server.calibration.status().0;
        let single = c.receivers.len() == 1;
        let mut panel = self
            .panel()
            .flex_1()
            .min_w_0()
            .child(div().text_lg().child("主从设备"))
            .child(self.button(
                "open-calibration",
                "校准与配置",
                true,
                Command::OpenCalibration,
                cx,
            ));
        let mut profiles = div().flex().flex_wrap().gap_2();
        for saved in &view.library.profiles {
            profiles = profiles.child(
                self.button(
                    ("profile", saved.id),
                    saved.name.clone(),
                    !busy,
                    Command::Profile(saved.id),
                    cx,
                )
                .when(view.library.active == Some(saved.id), |el| {
                    el.border_color(self.colors.accent)
                }),
            );
        }
        panel = panel.child(profiles);
        if profile.is_none() && !single {
            panel = panel.child("请打开校准窗口，指定主设备并保存音量对应关系。");
        }
        for receiver in &c.receivers {
            let Some(device) = &receiver.device else {
                panel = panel.child(format!("{}：等待设备状态", receiver.peer));
                continue;
            };
            let master = profile.is_some_and(|p| p.master.id == device.device_id);
            let master_ready = profile.is_some_and(|p| p.master.matches(device));
            let follower =
                profile.and_then(|p| p.followers.iter().find(|f| f.device.id == device.device_id));
            let direct = single && receiver.direct;
            let role = if direct {
                "单设备直通"
            } else if single {
                "设备不可用"
            } else if master {
                "主设备"
            } else if follower.is_some_and(|f| !f.mapping.is_empty() && f.device.matches(device)) {
                "从设备"
            } else if follower.is_some() {
                "从设备，未校准或当前不可用"
            } else {
                "未校准，等待校准配置"
            };
            let value = if direct {
                device.volume
            } else if master {
                profile.map_or(device.volume, |p| p.volume)
            } else {
                device.volume
            };
            let row = div()
                .flex()
                .flex_col()
                .gap_2()
                .child(format!(
                    "{} · {} · 实际 {}/{}",
                    device.name, role, device.volume, device.maximum
                ))
                .child(self.slider(
                    ("device-volume", receiver.id),
                    if master && !direct {
                        SliderKind::MasterPosition
                    } else {
                        SliderKind::Device(receiver.id)
                    },
                    if master && !direct {
                        available
                            .iter()
                            .position(|index| *index == value)
                            .unwrap_or(0) as u16
                    } else {
                        value
                    },
                    if master && !direct {
                        (0, available.len().saturating_sub(1) as u16)
                    } else {
                        (device.minimum, device.maximum)
                    },
                    if direct {
                        !device.fixed && !device.failed
                    } else {
                        master_ready && !busy && !available.is_empty()
                    },
                    cx,
                ));
            panel = panel.child(row);
        }
        if c.receivers.is_empty() {
            panel = panel.child("等待 Android 设备连接");
        }
        if let Some(profile) = profile {
            if !single
                && !c
                    .receivers
                    .iter()
                    .any(|r| r.device.as_ref().is_some_and(|d| profile.master.matches(d)))
            {
                panel = panel.child(format!("主设备 {} 未就绪，整组暂停", profile.master.name));
            }
            if !single {
                let available = available
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                panel = panel.child(div().text_color(self.colors.muted).child(
                    if available.is_empty() {
                        "无共同校准档位，整组暂停".to_owned()
                    } else {
                        format!("主设备可用档位：{available}")
                    },
                ));
            }
        }
        if single {
            panel = panel.child(
                div()
                    .text_color(self.colors.muted)
                    .child("单设备连接时直接播放，按手机系统媒体音量输出。"),
            );
        }
        panel.child(
            div()
                .text_color(self.colors.muted)
                .child(if view.message.is_empty() {
                    c.notice.clone()
                } else {
                    view.message
                }),
        )
    }

    fn information(&self, cx: &Context<Self>) -> Div {
        let info = &self.controller.server.info;
        let sample_type = match info.mix_sample_type.as_str() {
            "Float" => "浮点",
            "Int" => "整数",
            other => other,
        };
        let fingerprint = info
            .fingerprint
            .chars()
            .collect::<Vec<_>>()
            .chunks(48)
            .map(|chunk| chunk.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        self.panel()
            .flex_1()
            .min_w_0()
            .child(div().text_lg().child("服务信息"))
            .child(format!("输出设备：{}", info.device_name))
            .child(format!(
                "混音格式：{} Hz / {} 声道 / {} 位 {}",
                info.mix_sample_rate, info.mix_channels, info.mix_bits_per_sample, sample_type
            ))
            .child("传输格式：48000 Hz / 双声道 / i16 PCM")
            .child(format!("监听地址：{}", info.bind))
            .child("TLS 证书指纹")
            .child(div().font_family("Consolas").text_sm().child(fingerprint))
            .child(self.button(
                "copy-fingerprint",
                "复制指纹",
                true,
                Command::CopyFingerprint,
                cx,
            ))
            .child(format!("身份文件目录：{}", info.identity_dir.display()))
    }

    fn settings(&self) -> Div {
        let info = &self.controller.server.info;
        self.panel().flex_1().min_w_0()
            .child(div().text_lg().child("启动设置"))
            .child(format!("绑定地址：{}", info.bind))
            .child(format!("身份文件目录：{}", info.identity_dir.display()))
            .child(match &info.pairing {
                Ok(candidates) => format!("配对地址：{}", candidates.selected().endpoint),
                Err(error) => format!("无法配对：{error}"),
            })
            .child("Soundwave 采集 Windows 默认输出设备的音频。")
            .child(div().text_sm().text_color(self.colors.muted).child("如需修改启动设置，请退出程序，再使用以下参数启动："))
            .child(div().font_family("Consolas").text_sm().child("audio-stream-server\n  --bind <地址>\n  --identity-dir <目录>\n  --pairing-host <IPv4>"))
            .child(div().text_sm().text_color(self.colors.muted).child("使用 --pairing-host 指定用于配对的局域网网卡地址。"))
    }
}

impl Render for Dashboard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.colors = Colors::for_window(window);
        let c = &self.controller;
        let enabled = c.server.transmission.is_enabled();
        let busy = c.server.calibration.status().0;
        let status = if busy {
            "正在播放校准音".to_owned()
        } else if !enabled {
            "音频已暂停".into()
        } else if c.receivers.is_empty() {
            "等待连接".into()
        } else {
            let playing = c.receivers.iter().filter(|r| r.playing).count();
            format!("{} 台已连接，{playing} 台正在播放", c.receivers.len())
        };
        let content = match c.page {
            Page::Receivers => self.receivers(cx),
            Page::Information => self.information(cx),
            Page::Settings => self.settings(),
        };
        div()
            .id("dashboard")
            .size_full()
            .bg(self.colors.background)
            .text_color(self.colors.text)
            .font_family("Microsoft YaHei UI")
            .text_sm()
            .flex()
            .flex_col()
            .gap_4()
            .p_5()
            .on_key_down(|event, window, cx| {
                if event.keystroke.key == "tab" {
                    if event.keystroke.modifiers.shift {
                        window.focus_prev();
                    } else {
                        window.focus_next();
                    }
                    cx.stop_propagation();
                }
            })
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = None),
            )
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(div().text_2xl().child("Soundwave"))
                            .child(div().text_color(self.colors.muted).child(status)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(self.button(
                                "toggle",
                                if enabled {
                                    "暂停音频"
                                } else {
                                    "启用音频"
                                },
                                !busy,
                                Command::Toggle,
                                cx,
                            ))
                            .child(self.button("exit", "退出", true, Command::Exit, cx)),
                    ),
            )
            .child(
                div().flex().gap_2().children(
                    [
                        ("receivers-tab", "接收设备", Page::Receivers),
                        ("info-tab", "服务信息", Page::Information),
                        ("settings-tab", "设置", Page::Settings),
                    ]
                    .into_iter()
                    .map(|(id, label, page)| {
                        self.button(id, label, true, Command::Show(page), cx)
                            .when(c.page == page, |el| el.border_color(self.colors.accent))
                    }),
                ),
            )
            .child(
                div()
                    .id("content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap_4()
                            .child(self.pairing(cx))
                            .child(content),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(self.colors.muted)
                    .child("关闭窗口后仍在托盘运行。右键单击托盘图标可重新打开主窗口。"),
            )
    }
}
