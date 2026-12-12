use std::time::Duration;

use gpui::{prelude::*, *};
use windows::Win32::Foundation::POINT;

use super::{
    controls::SliderKind,
    dashboard::{Colors, Dashboard},
    model::Page,
    native,
};

const POPUP_WIDTH: f32 = 300.0;
const MAX_VISIBLE_DEVICES: usize = 5;

pub(super) struct TrayMenu {
    owner: Entity<Dashboard>,
    _activation: Subscription,
    _poll: Task<()>,
}

impl TrayMenu {
    fn new(owner: Entity<Dashboard>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let close_owner = owner.clone();
        window.on_window_should_close(cx, move |_, cx| {
            close_owner.update(cx, |dashboard, _| {
                dashboard.tray_menu = None;
                dashboard.dragging = None;
            });
            true
        });
        let blur_owner = owner.clone();
        let activation = cx.observe_window_activation(window, move |_, window, cx| {
            if !window.is_window_active() {
                blur_owner.update(cx, |dashboard, _| {
                    dashboard.tray_menu = None;
                    dashboard.dragging = None;
                });
                window.remove_window();
            }
        });
        let poll = cx.spawn_in(window, async move |this, cx| {
            loop {
                Timer::after(Duration::from_millis(100)).await;
                if this.update_in(cx, |_, _, cx| cx.notify()).is_err() {
                    break;
                }
            }
        });
        Self {
            owner,
            _activation: activation,
            _poll: poll,
        }
    }
}

impl Render for TrayMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = Colors::for_window(window);
        self.owner.update(cx, |dashboard, cx| {
            dashboard.colors = colors;
            dashboard.tray_menu_content(cx)
        })
    }
}

impl Dashboard {
    pub(super) fn open_tray_menu(&mut self, x: i32, y: i32, cx: &mut Context<Self>) {
        self.controller.refresh();
        if let Some(handle) = self.tray_menu.take() {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        let count = self.controller.receivers.len();
        let rows_height = if count == 0 {
            28.0
        } else {
            let visible = count.min(MAX_VISIBLE_DEVICES) as f32;
            visible * 60.0 + (visible - 1.0) * 10.0
        };
        let height = 12.0 + rows_height + 12.0 + 1.0 + 12.0 + 38.0 + 12.0;
        let owner = cx.entity();
        let anchor = POINT { x, y };
        cx.defer(move |cx| {
            let window_owner = owner.clone();
            let result = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        point(px(0.), px(0.)),
                        size(px(POPUP_WIDTH), px(height)),
                    ))),
                    titlebar: None,
                    focus: true,
                    show: true,
                    kind: WindowKind::PopUp,
                    is_movable: false,
                    is_resizable: false,
                    is_minimizable: false,
                    ..Default::default()
                },
                move |window, cx| {
                    native::position_popup(window, anchor, POPUP_WIDTH, height);
                    cx.new(|cx| TrayMenu::new(window_owner, window, cx))
                },
            );
            owner.update(cx, |dashboard, cx| {
                match result {
                    Ok(handle) => dashboard.tray_menu = Some(handle),
                    Err(error) => {
                        tracing::warn!(%error, "could not open tray popup menu");
                    }
                }
                cx.notify();
            });
        });
    }

    fn tray_menu_content(&self, cx: &Context<Self>) -> Stateful<Div> {
        let c = &self.controller;
        let colors = self.colors;
        let mut devices = div()
            .id("tray-devices")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2p5();
        for receiver in &c.receivers {
            let Some(device) = &receiver.device else {
                devices = devices.child(
                    div()
                        .text_color(colors.muted)
                        .child(format!("{}：等待设备状态", receiver.peer)),
                );
                continue;
            };
            let value = c.volume(receiver);
            let enabled = !device.fixed && !device.failed;
            let volume_label = if device.fixed {
                "音量固定".to_owned()
            } else if device.failed {
                "不可调".to_owned()
            } else {
                format!("{value}/{}", device.maximum)
            };
            let row = div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(device.name.clone()),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(colors.muted)
                                .child(volume_label),
                        ),
                )
                .child(self.slider(
                    ("tray-device-volume", receiver.id),
                    SliderKind::Device(receiver.id),
                    value,
                    (device.minimum, device.maximum),
                    enabled,
                    cx,
                ));
            devices = devices.child(row);
        }
        if c.receivers.is_empty() {
            devices = devices.child(div().text_color(colors.muted).child("暂无已连接设备"));
        }

        let open_main = self
            .action_button(
                "tray-open-main",
                "打开主窗口",
                true,
                |this, window, cx| {
                    this.tray_menu = None;
                    this.controller.page = Page::Receivers;
                    window.remove_window();
                    this.show_main(cx);
                    cx.notify();
                },
                cx,
            )
            .w_full()
            .flex()
            .justify_center()
            .flex_shrink_0();

        div()
            .id("tray-menu")
            .size_full()
            .bg(colors.panel)
            .text_color(colors.text)
            .border_1()
            .border_color(colors.border)
            .rounded_md()
            .font_family("Microsoft YaHei UI")
            .text_sm()
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.dragging = None),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.tray_menu = None;
                    this.dragging = None;
                    window.remove_window();
                }
            }))
            .child(devices)
            .child(div().h(px(1.)).w_full().bg(colors.border).flex_shrink_0())
            .child(open_main)
    }
}
