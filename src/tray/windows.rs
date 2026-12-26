//! The icon in the notification area of Windows.

use anyhow::Result;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, SetTimer, TranslateMessage,
};

use super::{Look, SIZE, change_pause, describe, draw, start_request};
use crate::control::Request;
use crate::run::Commands;

/// How often to look for a new status, in milliseconds.
const REFRESH: u32 = 1000;
fn icon(look: Look) -> Result<Icon> {
    Ok(Icon::from_rgba(draw(look), SIZE, SIZE)?)
}

/// Shows the icon until the program ends.
pub fn start(commands: Commands) {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _inside = runtime.enter();
        if let Err(e) = show(&commands) {
            commands.log(&format!("Cannot show the tray icon: {e:#}"));
        }
    });
}

fn show(commands: &Commands) -> Result<()> {
    let state = MenuItem::new("Starting", false, None);
    let sync = MenuItem::new("Sync now", true, None);
    let pause = MenuItem::new("Pause", true, None);
    let open = MenuItem::new("Open web page", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &state,
        &PredefinedMenuItem::separator(),
        &open,
        &sync,
        &pause,
        &PredefinedMenuItem::separator(),
        &quit,
    ])?;
    let mut shown = (Look::Syncing, "Starting");
    let mut is_paused = false;
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("S3 Sealed Sync: Starting")
        .with_icon(icon(shown.0)?)
        .build()?;

    // SAFETY: plain calls of the message loop, on the thread that owns the icon.
    unsafe { SetTimer(std::ptr::null_mut(), 0, REFRESH, None) };
    loop {
        let mut message: MSG = unsafe { std::mem::zeroed() };
        if unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } <= 0 {
            return Ok(());
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == open.id() {
                commands.open_page();
            } else if event.id == sync.id() {
                start_request(commands, Request::Sync { confirm: false });
            } else if event.id == pause.id() {
                change_pause(commands);
            } else if event.id == quit.id() {
                commands.quit();
            }
        }
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                commands.open_page();
            }
        }

        let status = commands.status();
        let new = describe(&status);
        if new != shown {
            state.set_text(new.1);
            tray.set_icon(Some(icon(new.0)?))?;
            tray.set_tooltip(Some(format!("S3 Sealed Sync: {}", new.1)))?;
            shown = new;
        }
        if status.is_paused != is_paused {
            is_paused = status.is_paused;
            pause.set_text(if is_paused { "Resume" } else { "Pause" });
        }
    }
}
