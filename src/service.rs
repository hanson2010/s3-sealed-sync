//! Starts `run` in the background and when the user logs in, without administrator rights.

use std::path::Path;

use anyhow::Result;

#[cfg(windows)]
mod system {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use std::process::Stdio;
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const NAME: &str = "s3-sealed-sync";

    /// The program that starts `run` without a console window.
    fn starter(program: &Path) -> Result<PathBuf> {
        let starter = program.with_file_name("s3-sealed-sync-background.exe");
        anyhow::ensure!(starter.is_file(), "{} is missing", starter.display());
        Ok(starter)
    }

    pub fn install(program: &Path, home: Option<&Path>) -> Result<()> {
        let starter = starter(program)?;
        let mut command = format!("\"{}\"", starter.display());
        if let Some(home) = home {
            command += &format!(" \"{}\"", home.display());
        }
        windows_registry::CURRENT_USER
            .create(KEY)?
            .set_string(NAME, &command)?;
        Ok(())
    }

    /// Keeps programs started from now on from holding this one's output open. Whoever reads
    /// that output would otherwise wait until they end.
    fn keep_output() {
        let outputs = [
            std::io::stdout().as_raw_handle(),
            std::io::stderr().as_raw_handle(),
        ];
        for output in outputs {
            // SAFETY: only changes a flag. An invalid handle is refused.
            unsafe { SetHandleInformation(output, HANDLE_FLAG_INHERIT, 0) };
        }
    }

    pub fn start(program: &Path, home: Option<&Path>) -> Result<()> {
        keep_output();
        std::process::Command::new(starter(program)?)
            .args(home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(())
    }

    pub fn is_installed() -> bool {
        let key = windows_registry::CURRENT_USER.open(KEY);
        key.is_ok_and(|key| key.get_string(NAME).is_ok())
    }

    pub fn uninstall() -> Result<()> {
        let key = windows_registry::CURRENT_USER.create(KEY)?;
        if key.get_string(NAME).is_ok() {
            key.remove_value(NAME)?;
        }
        Ok(())
    }
}

#[cfg(not(windows))]
pub const UNIT: &str = "s3-sealed-sync.service";

#[cfg(not(windows))]
mod system {
    use super::*;
    use anyhow::Context;
    use std::fs;
    use std::path::PathBuf;

    fn file() -> Result<PathBuf> {
        let variable = |name| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        let config = variable("XDG_CONFIG_HOME")
            .or_else(|| Some(variable("HOME")?.join(".config")))
            .context("could not find the folder for settings")?;
        Ok(config.join("systemd/user").join(UNIT))
    }

    fn systemctl(arguments: &[&str]) -> Result<()> {
        let output = std::process::Command::new("systemctl")
            .arg("--user")
            .args(arguments)
            .output()
            .context("could not run systemctl")?;
        let error = String::from_utf8_lossy(&output.stderr);
        anyhow::ensure!(
            output.status.success(),
            "systemctl failed: {}",
            error.trim()
        );
        Ok(())
    }

    pub fn install(program: &Path, home: Option<&Path>) -> Result<()> {
        let file = file()?;
        fs::create_dir_all(file.parent().context("no parent folder")?)?;
        fs::write(&file, unit(program, home)?)?;
        systemctl(&["daemon-reload"])?;
        systemctl(&["enable", UNIT])
    }

    pub fn start(_program: &Path, _home: Option<&Path>) -> Result<()> {
        systemctl(&["start", UNIT])
    }

    pub fn is_installed() -> bool {
        file().is_ok_and(|file| file.exists())
    }

    pub fn uninstall() -> Result<()> {
        let file = file()?;
        if file.exists() {
            systemctl(&["disable", UNIT])?;
            fs::remove_file(file)?;
            systemctl(&["daemon-reload"])?;
        }
        Ok(())
    }
}

/// The description of the service for systemd.
#[cfg(any(test, not(windows)))]
fn unit(program: &Path, home: Option<&Path>) -> Result<String> {
    use anyhow::Context;
    let quote = |text: &str| {
        let text = text.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{}\"", text.replace('%', "%%"))
    };
    let text = |path: &'_ Path| {
        let text = path.to_str().context("the path is not valid Unicode")?;
        anyhow::ensure!(!text.contains('\n'), "the path contains a line break");
        anyhow::Ok(text.to_owned())
    };
    let program = quote(&text(program)?);
    let environment = match home {
        Some(home) => {
            let setting = format!("S3_SEALED_SYNC_HOME={}", text(home)?);
            format!("Environment={}\n", quote(&setting))
        }
        None => String::new(),
    };
    // Tries again without end: right after login, the password store may still be locked.
    Ok(format!(
        "[Unit]\n\
         Description=S3 Sealed Sync\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         ExecStart={program} run\n\
         {environment}\
         Restart=on-failure\n\
         RestartSec=30\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    ))
}

/// The folder for settings, if it is not the usual one. The service must know it too.
fn changed_home() -> Result<Option<std::path::PathBuf>> {
    let home = std::env::var_os("S3_SEALED_SYNC_HOME").filter(|v| !v.is_empty());
    Ok(home.map(std::path::absolute).transpose()?)
}

/// Starts `run` at every login from now on.
pub fn install() -> Result<()> {
    system::install(&std::env::current_exe()?, changed_home()?.as_deref())
}

/// Starts `run` in the background now. Needs [`install`] first.
pub fn start() -> Result<()> {
    system::start(&std::env::current_exe()?, changed_home()?.as_deref())
}

/// Whether systemd started this program.
pub fn is_service() -> bool {
    #[cfg(target_os = "linux")]
    {
        let group = std::fs::read_to_string("/proc/self/cgroup");
        group.is_ok_and(|group| group.contains(UNIT))
    }
    #[cfg(not(target_os = "linux"))]
    false
}

pub fn is_installed() -> bool {
    system::is_installed()
}

/// Leaves a running program running.
pub fn uninstall() -> Result<()> {
    system::uninstall()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_are_quoted_for_systemd() {
        let program = Path::new(r#"/home/a b/50% "x" $y\z/s3-sealed-sync"#);
        let plain = unit(program, None).unwrap();
        let quoted = r#"ExecStart="/home/a b/50%% \"x\" $y\\z/s3-sealed-sync" run"#;
        assert!(plain.contains(quoted), "{plain}");
        assert!(!plain.contains("Environment"));
        let other = unit(program, Some(Path::new("/x y"))).unwrap();
        assert!(other.contains("Environment=\"S3_SEALED_SYNC_HOME=/x y\"\n"));
        assert!(unit(Path::new("/a\nb"), None).is_err());
    }
}
