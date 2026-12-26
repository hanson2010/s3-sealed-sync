//! Windows only: starts `s3-sealed-sync run` without a console window. Takes the folder for
//! settings as an optional argument.

#![windows_subsystem = "windows"]

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let program = std::env::current_exe()?.with_file_name("s3-sealed-sync.exe");
    let mut command = std::process::Command::new(program);
    command.args(["run", "--background"]);
    if let Some(home) = std::env::args_os().nth(1) {
        command.env("S3_SEALED_SYNC_HOME", home);
    }
    command.creation_flags(CREATE_NO_WINDOW).spawn()?;
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This program is for Windows only. Use `s3-sealed-sync service install`.");
}
