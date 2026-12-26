//! The icon in the panel of Linux desktops that support StatusNotifierItem.

use std::time::{Duration, Instant};

use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, ToolTip, TrayMethods};

use super::{Look, SIZE, change_pause, describe, draw, start_request};
use crate::control::Request;
use crate::run::Commands;

const REFRESH: Duration = Duration::from_secs(1);
const NAME: &str = "S3 Sealed Sync";

struct Tray {
    commands: Commands,
    shown: (Look, &'static str),
    is_paused: bool,
    opened: Option<Instant>,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        "s3-sealed-sync".into()
    }

    fn title(&self) -> String {
        NAME.into()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let mut data = draw(self.shown.0);
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1); // RGBA to ARGB
        }
        vec![Icon {
            width: SIZE as i32,
            height: SIZE as i32,
            data,
        }]
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: format!("{NAME}: {}", self.shown.1),
            ..ToolTip::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _token: Option<String>) {
        // A double click arrives as two clicks.
        let is_second = |at: Instant| at.elapsed() < Duration::from_secs(1);
        if !self.opened.is_some_and(is_second) {
            self.opened = Some(Instant::now());
            self.commands.open_page();
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let item = |label: &str, action: fn(&Commands)| {
            MenuItem::Standard(StandardItem {
                label: label.into(),
                activate: Box::new(move |tray: &mut Self, _token| action(&tray.commands)),
                ..StandardItem::default()
            })
        };
        let state = StandardItem {
            label: self.shown.1.into(),
            enabled: false,
            ..StandardItem::default()
        };
        let pause = if self.is_paused { "Resume" } else { "Pause" };
        vec![
            MenuItem::Standard(state),
            MenuItem::Separator,
            item("Open web page", Commands::open_page),
            item("Sync now", |commands| {
                start_request(commands, Request::Sync { confirm: false })
            }),
            item(pause, change_pause),
            MenuItem::Separator,
            item("Quit", Commands::quit),
        ]
    }
}

/// Shows the icon until the program ends. Without a desktop there is none.
pub fn start(commands: Commands) {
    tokio::spawn(async move {
        let tray = Tray {
            commands: commands.clone(),
            shown: (Look::Syncing, "Starting"),
            is_paused: false,
            opened: None,
        };
        // At login the program may start before the panel, which finds the icon later.
        let handle = match tray.assume_sni_available(true).spawn().await {
            Ok(handle) => handle,
            Err(e) => {
                if std::env::var_os("DISPLAY").is_some() {
                    commands.log(&format!("Cannot show the tray icon: {e}"));
                }
                return;
            }
        };
        let mut before = None;
        loop {
            let status = commands.status();
            let now = (describe(&status), status.is_paused);
            if before != Some(now) {
                before = Some(now);
                let update = handle.update(|tray| (tray.shown, tray.is_paused) = now);
                if update.await.is_none() {
                    return;
                }
            }
            tokio::time::sleep(REFRESH).await;
        }
    });
}
