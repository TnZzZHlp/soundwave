mod controls;
mod dashboard;
mod model;
mod native;
mod qr;
mod tray;
mod tray_menu;

use std::{cell::RefCell, rc::Rc};

use gpui::{prelude::*, *};
use tokio::sync::mpsc;

pub(crate) use native::{show_capture_complete, show_startup_error};

pub(crate) fn run(model: crate::application::state::ServerState) -> anyhow::Result<()> {
    let shutdown = model.shutdown.clone();
    let (sender, receiver) = mpsc::channel(16);
    let icons = match crate::icon::AppIcons::new() {
        Ok(icons) => Some(Rc::new(icons)),
        Err(error) => {
            tracing::warn!(%error, "could not create application icons");
            None
        }
    };
    let tray = tray::Tray::new(sender, model.transmission.clone(), icons.clone())?;
    let failure = Rc::new(RefCell::new(None));
    let startup_failure = failure.clone();
    Application::new().run(move |cx| {
        let bounds = Bounds::centered(None, size(px(1040.), px(820.)), cx);
        let window_icons = icons.clone();
        let result = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(920.), px(620.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Soundwave 服务端".into()),
                    ..Default::default()
                }),
                app_id: Some("Soundwave.Server".into()),
                ..Default::default()
            },
            move |window, cx| {
                let enabled = model.transmission.is_enabled();
                if let Some(icons) = &window_icons {
                    native::set_window_icons(window, icons.for_enabled(enabled));
                }
                cx.new(|cx| {
                    dashboard::Dashboard::new(model, tray, window_icons, receiver, window, cx)
                })
            },
        );
        match result {
            Ok(handle) => {
                let _ = handle.update(cx, |_, window, _| native::show(window));
            }
            Err(error) => {
                *startup_failure.borrow_mut() = Some(error);
                cx.quit();
            }
        }
    });
    shutdown.cancel();
    let error = failure.borrow_mut().take();
    error.map_or(Ok(()), Err)
}
