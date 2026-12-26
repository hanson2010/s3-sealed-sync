//! The tray icon: what it shows and offers on every system.

use crate::control::{Request, Status};
use crate::run::Commands;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::start;
#[cfg(windows)]
pub use windows::start;

const SIZE: u32 = 32;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Good,
    Syncing,
    Paused,
    Problem,
}

fn describe(status: &Status) -> (Look, &'static str) {
    if status.needs_setup {
        (Look::Problem, "Not set up yet")
    } else if status.is_syncing {
        (Look::Syncing, "Syncing")
    } else if status.is_paused {
        (Look::Paused, "Paused")
    } else if status.error.is_some() {
        (Look::Problem, "Cannot sync at the moment")
    } else if status.question.is_some() {
        (Look::Problem, "Waiting for you")
    } else if !status.problems.is_empty() {
        (Look::Problem, "Some files are not synced")
    } else if status.last_sync.is_none() {
        (Look::Syncing, "Starting")
    } else {
        (Look::Good, "Up to date")
    }
}

/// A coloured disc with a white shape: a check mark, dots, bars or an exclamation mark.
fn draw(look: Look) -> Vec<u8> {
    let colour = match look {
        Look::Good => [30, 142, 90],
        Look::Syncing => [38, 110, 200],
        Look::Paused => [110, 116, 124],
        Look::Problem => [200, 80, 20],
    };
    // Distance to a line from a to b.
    let line = |x: f32, y: f32, a: (f32, f32), b: (f32, f32)| {
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let length = (dx * dx + dy * dy).max(0.001);
        let t = (((x - a.0) * dx + (y - a.1) * dy) / length).clamp(0.0, 1.0);
        (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
    };
    let shape = |x: f32, y: f32| {
        let distance = match look {
            Look::Good => {
                line(x, y, (9.5, 16.5), (14.0, 21.0)).min(line(x, y, (14.0, 21.0), (22.5, 11.5)))
            }
            Look::Syncing => [9.5, 16.0, 22.5]
                .map(|at| (x - at).hypot(y - 16.0))
                .into_iter()
                .fold(f32::MAX, f32::min),
            Look::Paused => {
                line(x, y, (12.5, 11.0), (12.5, 21.0)).min(line(x, y, (19.5, 11.0), (19.5, 21.0)))
            }
            Look::Problem => line(x, y, (16.0, 8.5), (16.0, 17.5)).min((x - 16.0).hypot(y - 23.0)),
        };
        (2.4 - distance).clamp(0.0, 1.0)
    };
    let pixels = (0..SIZE * SIZE).flat_map(|i| {
        let (x, y) = ((i % SIZE) as f32 + 0.5, (i / SIZE) as f32 + 0.5);
        let inside = (15.5 - (x - 16.0).hypot(y - 16.0)).clamp(0.0, 1.0);
        let white = shape(x, y);
        let mix = |c: i32| (c as f32 + (255.0 - c as f32) * white) as u8;
        [
            mix(colour[0]),
            mix(colour[1]),
            mix(colour[2]),
            (inside * 255.0) as u8,
        ]
    });
    pixels.collect()
}

fn start_request(commands: &Commands, request: Request) {
    let commands = commands.clone();
    tokio::spawn(async move { commands.carry_out(request).await });
}

fn change_pause(commands: &Commands) {
    let request = match commands.status().is_paused {
        true => Request::Resume,
        false => Request::Pause,
    };
    start_request(commands, request);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_differ_and_have_transparent_corners() {
        let looks = [Look::Good, Look::Syncing, Look::Paused, Look::Problem];
        let icons = looks.map(draw);
        for (i, pixels) in icons.iter().enumerate() {
            assert_eq!(pixels.len(), (SIZE * SIZE * 4) as usize);
            assert_eq!(pixels[3], 0);
            assert!(icons[..i].iter().all(|other| other != pixels));
        }
        // To look at them.
        if let Ok(path) = std::env::var("SHOW_ICONS") {
            std::fs::write(path, icons.concat()).unwrap();
        }
    }
}
