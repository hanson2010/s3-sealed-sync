//! Opens the web page in the user's browser.

#[cfg(target_os = "linux")]
use anyhow::Context;
use anyhow::Result;

pub fn open(link: &str) -> Result<()> {
    #[cfg(target_os = "linux")]
    if crate::service::is_service() {
        return open_from_service(link);
    }
    Ok(opener::open_browser(link)?)
}

/// Has systemd start the browser. It knows the desktop, which may have started after this
/// program, and the browser stays open when this program ends.
#[cfg(target_os = "linux")]
fn open_from_service(link: &str) -> Result<()> {
    let done = std::process::Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--property=KillMode=process",
        ])
        .args(["xdg-open", link])
        .output()
        .context("could not start systemd-run")?;
    anyhow::ensure!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr).trim()
    );
    Ok(())
}
