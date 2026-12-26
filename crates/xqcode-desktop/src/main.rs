use futures::StreamExt;
use gpui::{
    App, Bounds, Global, KeyBinding, Menu, MenuItem, SystemMenuType, TitlebarOptions, WindowBounds,
    WindowHandle, WindowOptions, actions, point, prelude::*, px, size,
};
use gpui_platform::application;
use std::sync::atomic::{AtomicBool, Ordering};
use xqcode_desktop::{
    XqcodeApp,
    state::{SettingsTab, SplitAxis},
    tray::{self, TrayCommand, TrayHandle},
};

static QUIT_INITIATED: AtomicBool = AtomicBool::new(false);

actions!(
    xqcode,
    [
        OpenSettings,
        OpenShepherd,
        CloseWindow,
        Quit,
        QuitCompletely,
        SplitPaneRight,
        SplitPaneDown,
        CloseFocusedPane,
        FocusNextPane,
        FocusPrevPane,
        MovePaneForward,
        MovePaneBackward,
        EqualizeSplits,
        ToggleVoiceCapture,
    ]
);

struct GlobalTray(Option<TrayHandle>);
impl Global for GlobalTray {}

struct GlobalMainWindow(Option<WindowHandle<XqcodeApp>>);
impl Global for GlobalMainWindow {}

fn open_or_focus_main_window(cx: &mut App, open_settings_after: bool) {
    tray::set_foreground_mode(true);
    if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0)
        && handle
            .update(cx, |app, window, cx| {
                window.activate_window();
                if open_settings_after {
                    app.open_settings(SettingsTab::General, cx);
                }
            })
            .is_ok()
    {
        cx.activate(true);
        return;
    }

    let bounds = parse_env_window_bounds()
        .unwrap_or_else(|| Bounds::centered(None, size(px(1380.0), px(880.0)), cx));
    let task = cx.open_window(
        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("xQcode".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(14.0), px(17.0))),
            }),
            ..Default::default()
        },
        move |window, cx| {
            cx.new(|cx| {
                let mut app = XqcodeApp::new(window, cx);
                if open_settings_after {
                    app.open_settings(SettingsTab::General, cx);
                }
                app
            })
        },
    );
    cx.spawn(async move |cx| {
        if let Ok(handle) = task.await {
            cx.update(|cx| {
                cx.set_global(GlobalMainWindow(Some(handle)));
            });
            if let Ok(cmd_path) = std::env::var("XQCODE_TLA_CMD_FILE")
                && !cmd_path.trim().is_empty()
            {
                let state_path = std::env::var("XQCODE_TLA_STATE_FILE").ok();
                let mut processed_lines: usize = 0;
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(80))
                        .await;
                    let content = std::fs::read_to_string(&cmd_path).unwrap_or_default();
                    let all_lines: Vec<String> = content.lines().map(ToString::to_string).collect();
                    let mut should_quit = false;
                    let mut ran_any = false;
                    if all_lines.len() > processed_lines {
                        let pending = all_lines[processed_lines..].to_vec();
                        processed_lines = all_lines.len();
                        let _ = handle.update(cx, |app, _, cx| {
                            for line in &pending {
                                if app.apply_tla_driver_command(line, cx) {
                                    should_quit = true;
                                }
                                ran_any = true;
                            }
                        });
                    }
                    if let Some(ref sp) = state_path
                        && (ran_any || !std::path::Path::new(sp).exists())
                    {
                        let snap = handle.read_with(cx, |app, _| app.tla_state_snapshot()).ok();
                        if let Some(val) = snap
                            && let Ok(text) = serde_json::to_string_pretty(&val)
                        {
                            let tmp = format!("{sp}.tmp");
                            if std::fs::write(&tmp, text).is_ok() {
                                let _ = std::fs::rename(&tmp, sp);
                            }
                        }
                    }
                    if should_quit {
                        cx.update(|cx| perform_strict_quit(cx, false));
                        break;
                    }
                }
            }
        }
    })
    .detach();
    cx.activate(true);
}

fn parse_env_window_bounds() -> Option<Bounds<gpui::Pixels>> {
    let raw = std::env::var("XQCODE_WINDOW_BOUNDS").ok()?;
    let nums: Vec<f32> = raw
        .split(',')
        .filter_map(|s| s.trim().parse::<f32>().ok())
        .collect();
    if nums.len() == 4 && nums[2] > 100.0 && nums[3] > 100.0 {
        Some(Bounds::new(
            point(px(nums[0]), px(nums[1])),
            size(px(nums[2]), px(nums[3])),
        ))
    } else {
        None
    }
}

fn open_settings_in_main_window(cx: &mut App) {
    open_or_focus_main_window(cx, true);
}

fn stop_local_daemon() {
    let sock = xqcode_desktop::daemon_bridge::default_socket_path();
    let gracefully_stopped = xqcode_desktop::daemon_bridge::shutdown_daemon_sync(&sock, true);
    #[cfg(unix)]
    if !gracefully_stopped {
        let _ = std::process::Command::new("/usr/bin/pkill")
            .args(["-TERM", "-x", "xqcd"])
            .status();
        std::thread::sleep(std::time::Duration::from_millis(180));
        if sock.exists() {
            let _ = std::process::Command::new("/usr/bin/pkill")
                .args(["-KILL", "-x", "xqcd"])
                .status();
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(xqcode_desktop::daemon_bridge::pid_file_for_socket(&sock));
        }
    }
}

/// Strictly terminates the desktop application (and optionally the local `xqcd` daemon).
/// Removes the macOS menu bar tray item immediately, stops background daemon-bridge loops,
/// closes all windows, calls `cx.quit()`, and arms a detached watchdog so the process can
/// never linger as an unclosable background app.
fn perform_strict_quit(cx: &mut App, stop_daemon: bool) {
    if QUIT_INITIATED.swap(true, Ordering::AcqRel) {
        return;
    }

    xqcode_desktop::daemon_bridge::mark_app_quitting();

    if cx.has_global::<GlobalTray>()
        && let Some(mut handle) = cx.global_mut::<GlobalTray>().0.take()
    {
        handle.teardown();
    }

    if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
        let _ = handle.update(cx, |app, _, _| {
            app.shutdown_bridge_now();
        });
    }

    if stop_daemon {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            stop_local_daemon();
            let _ = done_tx.send(());
        });
        let _ = done_rx.recv_timeout(std::time::Duration::from_millis(2200));
    }

    // Close all open GPUI windows before requesting platform quit.
    let windows: Vec<_> = cx.windows().into_iter().collect();
    for window in windows {
        let _ = window.update(cx, |_, window, _| {
            window.remove_window();
        });
    }

    // Hard-exit watchdog guarantees the process strictly terminates even if a platform
    // runloop or background thread resists shutdown.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(700));
        std::process::exit(0);
    });

    cx.quit();
}

fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .try_init();

    let app = application().with_assets(xqcode_desktop::icons::EmbeddedAssets);
    app.on_reopen(|cx: &mut App| {
        if !QUIT_INITIATED.load(Ordering::Acquire) {
            open_or_focus_main_window(cx, false);
        }
    });

    app.run(|cx: &mut App| {
        // Register bundled MesloLGS NF Nerd Font before opening any window.
        xqcode_desktop::theme::register_bundled_fonts(cx);

        // Install macOS top-right menu bar icon (left-click: open, right-click: quit menu).
        if let Some((handle, mut tray_rx)) = tray::install_tray() {
            cx.set_global(GlobalTray(Some(handle)));
            cx.spawn(async move |cx| {
                while let Some(cmd) = tray_rx.next().await {
                    cx.update(|cx| match cmd {
                        TrayCommand::ShowWindow => {
                            if !QUIT_INITIATED.load(Ordering::Acquire) {
                                open_or_focus_main_window(cx, false);
                            }
                        }
                        TrayCommand::OpenSettings => {
                            if !QUIT_INITIATED.load(Ordering::Acquire) {
                                open_settings_in_main_window(cx);
                            }
                        }
                        TrayCommand::QuitApp => perform_strict_quit(cx, false),
                        TrayCommand::QuitCompletely => perform_strict_quit(cx, true),
                    });
                }
            })
            .detach();
        }

        cx.on_action(|_: &OpenSettings, cx: &mut App| {
            open_settings_in_main_window(cx);
        });
        cx.on_action(|_: &OpenShepherd, cx: &mut App| {
            open_or_focus_main_window(cx, false);
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.open_assistant(cx);
                });
            }
        });
        cx.on_action(|_: &CloseWindow, cx: &mut App| {
            if let Some(window) = cx.active_window() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            }
        });
        cx.on_action(|_: &Quit, cx: &mut App| perform_strict_quit(cx, false));
        cx.on_action(|_: &QuitCompletely, cx: &mut App| perform_strict_quit(cx, true));
        cx.on_action(|_: &SplitPaneRight, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.split_focused_pane(SplitAxis::Horizontal, None, cx);
                });
            }
        });
        cx.on_action(|_: &SplitPaneDown, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.split_focused_pane(SplitAxis::Vertical, None, cx);
                });
            }
        });
        cx.on_action(|_: &CloseFocusedPane, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.close_focused_pane(cx);
                });
            }
        });
        cx.on_action(|_: &FocusNextPane, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.cycle_focus_pane(true, cx);
                });
            }
        });
        cx.on_action(|_: &FocusPrevPane, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.cycle_focus_pane(false, cx);
                });
            }
        });
        cx.on_action(|_: &MovePaneForward, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.move_focused_pane(true, cx);
                });
            }
        });
        cx.on_action(|_: &MovePaneBackward, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.move_focused_pane(false, cx);
                });
            }
        });
        cx.on_action(|_: &EqualizeSplits, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.equalize_splits(cx);
                });
            }
        });
        cx.on_action(|_: &ToggleVoiceCapture, cx: &mut App| {
            if let Some(handle) = cx.try_global::<GlobalMainWindow>().and_then(|g| g.0) {
                let _ = handle.update(cx, |app, _, cx| {
                    app.toggle_voice_capture(cx);
                });
            }
        });

        cx.bind_keys([
            KeyBinding::new("cmd-,", OpenSettings, None),
            KeyBinding::new("cmd-0", OpenShepherd, None),
            KeyBinding::new("ctrl-0", OpenShepherd, None),
            KeyBinding::new("cmd-w", CloseWindow, None),
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("ctrl-q", Quit, None),
            KeyBinding::new("cmd-alt-q", QuitCompletely, None),
            KeyBinding::new("ctrl-alt-q", QuitCompletely, None),
            KeyBinding::new("cmd-d", SplitPaneRight, None),
            KeyBinding::new("cmd-shift-d", SplitPaneDown, None),
            KeyBinding::new("cmd-shift-w", CloseFocusedPane, None),
            KeyBinding::new("cmd-]", FocusNextPane, None),
            KeyBinding::new("cmd-[", FocusPrevPane, None),
            KeyBinding::new("cmd-shift-]", MovePaneForward, None),
            KeyBinding::new("cmd-shift-[", MovePaneBackward, None),
            KeyBinding::new("cmd-shift-=", EqualizeSplits, None),
            KeyBinding::new("cmd-shift-v", ToggleVoiceCapture, None),
        ]);

        // On macOS, closing the window keeps xQcode reachable in the menu bar unless Quit was
        // requested; on non-macOS platforms (no menu bar tray), closing the last window strictly quits.
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.set_global(GlobalMainWindow(None));
                if QUIT_INITIATED.load(Ordering::Acquire) {
                    cx.quit();
                    return;
                }
                #[cfg(target_os = "macos")]
                {
                    tray::set_foreground_mode(false);
                }
                #[cfg(not(target_os = "macos"))]
                {
                    perform_strict_quit(cx, false);
                }
            }
        })
        .detach();

        cx.set_menus([
            Menu::new("xQcode").items([
                MenuItem::action("Open Shepherd", OpenShepherd),
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit xQcode (Keep Daemon)", Quit),
                MenuItem::action("Quit Completely (App + Daemon)", QuitCompletely),
            ]),
            Menu::new("File").items([
                MenuItem::action("Close Window to Menu Bar", CloseWindow),
                MenuItem::separator(),
                MenuItem::action("Voice Push-to-Talk", ToggleVoiceCapture),
            ]),
            Menu::new("Pane").items([
                MenuItem::action("Split Pane Right", SplitPaneRight),
                MenuItem::action("Split Pane Down", SplitPaneDown),
                MenuItem::separator(),
                MenuItem::action("Focus Next Pane", FocusNextPane),
                MenuItem::action("Focus Previous Pane", FocusPrevPane),
                MenuItem::action("Swap / Move Pane Forward", MovePaneForward),
                MenuItem::action("Swap / Move Pane Backward", MovePaneBackward),
                MenuItem::separator(),
                MenuItem::action("Equalize Splits", EqualizeSplits),
                MenuItem::separator(),
                MenuItem::action("Close Focused Pane", CloseFocusedPane),
            ]),
        ]);

        open_or_focus_main_window(cx, false);
    });

    // Ensure zero lingering background threads can keep the process alive after app.run() exits.
    std::process::exit(0);
}
