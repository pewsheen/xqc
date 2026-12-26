#[cfg(not(target_os = "macos"))]
use futures::channel::mpsc::{self, UnboundedReceiver};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    OpenSettings,
    QuitApp,
    QuitCompletely,
}

#[cfg(target_os = "macos")]
mod macos {
    use super::TrayCommand;
    use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
    use objc2::AnyThread;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSEventMask, NSEventModifierFlags,
        NSEventType, NSImage, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem,
        NSVariableStatusItemLength,
    };
    use objc2_foundation::{NSData, NSObject, NSSize, NSString};
    use std::cell::RefCell;

    const MENUBAR_ICON_PNG: &[u8] = include_bytes!("../assets/icons/menubar_icon@2x.png");
    const DOCK_ICON_PNG: &[u8] = include_bytes!("../assets/icons/app_icon_256.png");

    fn load_embedded_image(
        bytes: &[u8],
        point_size: Option<(f64, f64)>,
        template: bool,
    ) -> Option<Retained<NSImage>> {
        let data = NSData::with_bytes(bytes);
        let img = NSImage::initWithData(NSImage::alloc(), &data)?;
        if let Some((w, h)) = point_size {
            img.setSize(NSSize::new(w, h));
        }
        img.setTemplate(template);
        Some(img)
    }

    pub struct TrayIvars {
        tx: UnboundedSender<TrayCommand>,
        status_item: RefCell<Option<Retained<NSStatusItem>>>,
        menu: RefCell<Option<Retained<NSMenu>>>,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[thread_kind = MainThreadOnly]
        #[name = "XqcodeMenuBarTrayTarget"]
        #[ivars = TrayIvars]
        struct XqcodeTrayTarget;

        impl XqcodeTrayTarget {
            #[unsafe(method(onTrayClick:))]
            fn on_tray_click(&self, _sender: Option<&AnyObject>) {
                let Some(mtm) = MainThreadMarker::new() else {
                    return;
                };
                let app = NSApplication::sharedApplication(mtm);
                let is_right_click = app.currentEvent().is_some_and(|ev| {
                    let kind = ev.r#type();
                    let mods = ev.modifierFlags();
                    kind == NSEventType::RightMouseUp
                        || kind == NSEventType::RightMouseDown
                        || mods.contains(NSEventModifierFlags::Control)
                });

                if is_right_click {
                    let item = self.ivars().status_item.borrow().clone();
                    let menu = self.ivars().menu.borrow().clone();
                    if let (Some(item), Some(menu)) = (item, menu) {
                        #[allow(deprecated)]
                        item.popUpStatusItemMenu(&menu);
                    }
                } else {
                    let _ = self.ivars().tx.unbounded_send(TrayCommand::ShowWindow);
                }
            }

            #[unsafe(method(onOpenWindow:))]
            fn on_open_window(&self, _sender: Option<&AnyObject>) {
                let _ = self.ivars().tx.unbounded_send(TrayCommand::ShowWindow);
            }

            #[unsafe(method(onOpenSettings:))]
            fn on_open_settings(&self, _sender: Option<&AnyObject>) {
                let _ = self.ivars().tx.unbounded_send(TrayCommand::OpenSettings);
            }

            #[unsafe(method(onQuitApp:))]
            fn on_quit_app(&self, _sender: Option<&AnyObject>) {
                self.detach_status_item();
                let _ = self.ivars().tx.unbounded_send(TrayCommand::QuitApp);
                // Safety fallback: if GPUI is idle in Accessory mode (0 windows open) or inside
                // a nested menu tracking loop and does not process the channel promptly, force
                // strict exit so the app can never stay stuck in the background.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(900));
                    std::process::exit(0);
                });
            }

            #[unsafe(method(onQuitCompletely:))]
            fn on_quit_completely(&self, _sender: Option<&AnyObject>) {
                self.detach_status_item();
                let _ = self.ivars().tx.unbounded_send(TrayCommand::QuitCompletely);
                // Safety fallback: ensure both local xqcd and the desktop app terminate even if
                // GPUI's async task loop is asleep in Accessory mode.
                std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_millis(1200));
                    let sock = crate::daemon_bridge::default_socket_path();
                    let _ = crate::daemon_bridge::shutdown_daemon_sync(&sock, true);
                    std::process::exit(0);
                });
            }
        }
    );

    impl XqcodeTrayTarget {
        fn new(mtm: MainThreadMarker, tx: UnboundedSender<TrayCommand>) -> Retained<Self> {
            let this = mtm.alloc::<Self>().set_ivars(TrayIvars {
                tx,
                status_item: RefCell::new(None),
                menu: RefCell::new(None),
            });
            unsafe { msg_send![super(this), init] }
        }

        fn detach_status_item(&self) {
            let item = self
                .ivars()
                .status_item
                .try_borrow_mut()
                .ok()
                .and_then(|mut slot| slot.take());
            let menu = self
                .ivars()
                .menu
                .try_borrow_mut()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some(mtm) = MainThreadMarker::new() {
                if let Some(ref item) = item {
                    if let Some(button) = item.button(mtm) {
                        unsafe {
                            button.setTarget(None);
                            button.setAction(None);
                        }
                    }
                    NSStatusBar::systemStatusBar().removeStatusItem(item);
                }
                if let Some(ref menu) = menu {
                    for m_item in menu.itemArray() {
                        unsafe {
                            m_item.setTarget(None);
                            m_item.setAction(None);
                        }
                    }
                }
            }
        }
    }

    pub struct TrayHandle {
        _target: Retained<XqcodeTrayTarget>,
        _status_item: Retained<NSStatusItem>,
        _menu: Retained<NSMenu>,
    }

    impl TrayHandle {
        pub fn teardown(&mut self) {
            self._target.detach_status_item();
            if let Some(mtm) = MainThreadMarker::new() {
                if let Some(button) = self._status_item.button(mtm) {
                    unsafe {
                        button.setTarget(None);
                        button.setAction(None);
                    }
                }
                for item in self._menu.itemArray() {
                    unsafe {
                        item.setTarget(None);
                        item.setAction(None);
                    }
                }
                NSStatusBar::systemStatusBar().removeStatusItem(&self._status_item);
            }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            self.teardown();
        }
    }

    pub fn install_tray() -> Option<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
        let mtm = MainThreadMarker::new()?;
        let (tx, rx) = mpsc::unbounded();
        let target = XqcodeTrayTarget::new(mtm, tx);

        let status_bar = NSStatusBar::systemStatusBar();
        let status_item = status_bar.statusItemWithLength(NSVariableStatusItemLength);

        // Set the custom xQcode Dock / app switcher icon (works for both .app and `cargo run`).
        if let Some(dock_img) = load_embedded_image(DOCK_ICON_PNG, None, false) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&dock_img));
            }
        }

        if let Some(button) = status_item.button(mtm) {
            if let Some(img) = load_embedded_image(MENUBAR_ICON_PNG, Some((18.0, 18.0)), true) {
                button.setImage(Some(&img));
            } else {
                let sym_name = NSString::from_str("terminal.fill");
                let desc = NSString::from_str("xQcode");
                if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                    &sym_name,
                    Some(&desc),
                ) {
                    img.setTemplate(true);
                    button.setImage(Some(&img));
                } else {
                    button.setTitle(&NSString::from_str("xQc"));
                }
            }
            button.setToolTip(Some(&NSString::from_str(
                "xQcode (Click to open · Right-click for menu)",
            )));
            let mask = NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp;
            let _ = button.sendActionOn(mask);
            unsafe {
                button.setTarget(Some(&target));
                button.setAction(Some(sel!(onTrayClick:)));
            }
        }

        // Build native right-click context menu.
        let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("xQcode"));
        let empty_key = NSString::from_str("");

        let item_open = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Open xQcode"),
                Some(sel!(onOpenWindow:)),
                &empty_key,
            )
        };
        unsafe { item_open.setTarget(Some(&target)) };
        menu.addItem(&item_open);

        let item_settings = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Settings…"),
                Some(sel!(onOpenSettings:)),
                &NSString::from_str(","),
            )
        };
        unsafe { item_settings.setTarget(Some(&target)) };
        menu.addItem(&item_settings);

        menu.addItem(&NSMenuItem::separatorItem(mtm));

        let item_quit_app = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit xQcode (Keep Daemon)"),
                Some(sel!(onQuitApp:)),
                &empty_key,
            )
        };
        unsafe { item_quit_app.setTarget(Some(&target)) };
        menu.addItem(&item_quit_app);

        let item_quit_all = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                mtm.alloc(),
                &NSString::from_str("Quit Completely (App + Daemon)"),
                Some(sel!(onQuitCompletely:)),
                &empty_key,
            )
        };
        unsafe { item_quit_all.setTarget(Some(&target)) };
        menu.addItem(&item_quit_all);

        *target.ivars().status_item.borrow_mut() = Some(status_item.clone());
        *target.ivars().menu.borrow_mut() = Some(menu.clone());

        let handle = TrayHandle {
            _target: target,
            _status_item: status_item,
            _menu: menu,
        };
        Some((handle, rx))
    }

    pub fn set_foreground_mode(foreground: bool) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let app = NSApplication::sharedApplication(mtm);
        let policy = if foreground {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        };
        let _ = app.setActivationPolicy(policy);
        if foreground {
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos::{TrayHandle, install_tray, set_foreground_mode};

#[cfg(not(target_os = "macos"))]
pub struct TrayHandle;

#[cfg(not(target_os = "macos"))]
impl TrayHandle {
    pub fn teardown(&mut self) {}
}

#[cfg(not(target_os = "macos"))]
pub fn install_tray() -> Option<(TrayHandle, UnboundedReceiver<TrayCommand>)> {
    let (_tx, rx) = mpsc::unbounded();
    Some((TrayHandle, rx))
}

#[cfg(not(target_os = "macos"))]
pub fn set_foreground_mode(_foreground: bool) {}
