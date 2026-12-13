use futures::StreamExt;
use gpui::{
    App, Bounds, Global, KeyBinding, Menu, MenuItem, SystemMenuType, TitlebarOptions,
    WindowBounds, WindowOptions, actions, point, prelude::*, px, size,
};
use gpui_platform::application;
use xqcode_desktop::{
    XqcodeApp,
    tray::{self, TrayCommand, TrayHandle},
};

actions!(xqcode, [CloseWindow, Quit, QuitCompletely]);

struct GlobalTray(#[allow(dead_code)] TrayHandle);
impl Global for GlobalTray {}

fn open_or_focus_main_window(cx: &mut App) {
    tray::set_foreground_mode(true);
    if let Some(existing) = cx.windows().into_iter().next() {
        let _ = existing.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
        return;
    }

    let bounds = Bounds::centered(None, size(px(1380.0), px(880.0)), cx);
    cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("xQcode".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(14.0), px(17.0))),
            }),
            ..Default::default()
        },
        |window, cx| cx.new(|cx| XqcodeApp::new(window, cx)),
    )
    .detach_and_log_err(cx);
    cx.activate(true);
}

fn stop_local_daemon() {
    let sock = xqcode_desktop::daemon_bridge::default_socket_path();
    let gracefully_stopped = xqcode_desktop::daemon_bridge::shutdown_daemon_sync(&sock, true);
    #[cfg(unix)]
    if !gracefully_stopped {
        let _ = std::process::Command::new("/usr/bin/pkill")
            .args(["-TERM", "-x", "xqcd"])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(120));
        if sock.exists() {
            let _ = std::fs::remove_file(&sock);
        }
    }
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let app = application();
    app.on_reopen(|cx: &mut App| {
        open_or_focus_main_window(cx);
    });

    app.run(|cx: &mut App| {
        // Install macOS top-right menu bar icon (left-click: open, right-click: quit menu).
        if let Some((handle, mut tray_rx)) = tray::install_tray() {
            cx.set_global(GlobalTray(handle));
            cx.spawn(async move |cx| {
                while let Some(cmd) = tray_rx.next().await {
                    let _ = cx.update(|cx| match cmd {
                        TrayCommand::ShowWindow => open_or_focus_main_window(cx),
                        TrayCommand::QuitApp => cx.quit(),
                        TrayCommand::QuitCompletely => {
                            stop_local_daemon();
                            cx.quit();
                        }
                    });
                }
            })
            .detach();
        }

        cx.on_action(|_: &CloseWindow, cx: &mut App| {
            if let Some(window) = cx.active_window() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
        });
        cx.on_action(|_: &Quit, cx: &mut App| cx.quit());
        cx.on_action(|_: &QuitCompletely, cx: &mut App| {
            stop_local_daemon();
            cx.quit();
        });

        cx.bind_keys([
            KeyBinding::new("cmd-w", CloseWindow, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);

        // Closing the window only hides the foreground UI; xQcode stays alive in the menu bar.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                tray::set_foreground_mode(false);
            }
        })
        .detach();

        cx.set_menus([
            Menu::new("xQcode").items([
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit xQcode (Keep Daemon)", Quit),
                MenuItem::action("Quit Completely (App + Daemon)", QuitCompletely),
            ]),
            Menu::new("File").items([MenuItem::action("Close Window to Menu Bar", CloseWindow)]),
        ]);

        open_or_focus_main_window(cx);
    });
}
