# S3 Sealed Sync

Keeps one folder in sync on several devices through your own Cloudflare R2 bucket. File names and contents are encrypted before they leave a device. File sizes, times and the number of files are not hidden.

Runs on Windows x64, and on x64 or ARM64 Linux with glibc 2.31 or newer (Debian 11, Kylin V10 SP1).

## Install

Unpack the archive for your system into a permanent folder. On Windows, keep both `.exe` files together.

## Set up

You need an R2 bucket that is empty, or an unused prefix in one, and an R2 API token with "Object Read & Write" permission for it.

1. Start the program from its folder. Its web page opens in your browser; if it does not, run `s3-sealed-sync open`.

   ```
   .\s3-sealed-sync.exe run     # Windows
   ./s3-sealed-sync run         # Linux
   ```

2. Fill in the page and click **Continue**:

   | Field | What to enter |
   |---|---|
   | Folder to sync | Full path; the folder is created if it does not exist |
   | Name of this device | Shown in the trash and in the names of conflict copies |
   | Endpoint | `https://<account id>.r2.cloudflarestorage.com` |
   | Bucket name | The name of your R2 bucket |
   | Prefix (optional) | Uses only this part of the bucket |
   | Access key ID, Secret access key | From your R2 API token |
   | Keys on this device | The system's password store, or an unencrypted file |

3. For a new bucket, choose a passphrase. On your other devices, enter the same bucket and prefix, then the same passphrase.
4. Click **Start syncing**.

**A lost passphrase cannot be recovered.** A device that is already set up keeps working, but no other device can be added.

You can change all of this later under Settings on the page, except the passphrase of a bucket.

On a computer without a browser, use `s3-sealed-sync init` instead; `s3-sealed-sync init --help` lists its options.

## Run in a terminal or as a service

| | In a terminal | As a service |
|---|---|---|
| Start | `s3-sealed-sync run` | `s3-sealed-sync service install`, or switch it on under Settings on the page |
| Runs | Until you press Ctrl+C or close the terminal | In the background, without a terminal |
| Starts at login | No | Yes |
| Messages | In the terminal | Windows: `run.log` in the settings folder. Linux: `journalctl --user -u s3-sealed-sync` |

Only one of them runs at a time: switching the service on while the program runs in a terminal ends that one and continues in the background.

`s3-sealed-sync stop`, or Quit in the tray menu, ends the program in both cases. The service starts again at the next login. `s3-sealed-sync service uninstall` prevents that, but does not end the running program.

The service belongs to your user account and needs no administrator rights. It runs only after you log in. On Windows it is a login entry, not listed under Windows Services. On Linux it is a systemd user service.

## Use

| Command | What it does |
|---|---|
| `run` | Keeps the folder in sync until it is stopped. If it is already running, opens its web page |
| `stop` | Ends `run` |
| `open` | Opens the web page: status, activity, conflict copies, trash, settings |
| `status` | Shows what `run` is doing |
| `pause`, `resume` | Pauses and continues `run`; a pause also lasts after a restart |
| `sync` | Syncs once |
| `trash list` | Lists files deleted in the last 30 days |
| `trash restore <path>...` | Restores deleted files, or everything deleted in a folder, on all devices |
| `service install`, `service uninstall` | Switches the service on or off |

`run` also shows a tray icon; `run --no-tray` does not. To open the page, double-click the icon on Windows or click it on Linux. On Linux the desktop must support tray icons: Kylin and KDE do, GNOME needs the AppIndicator extension.

## Exclude files

Under Settings on the page, choose what this device does not sync:

- **By size:** files bigger or smaller than a size, or inside or outside a range.
- **By name:** files, folders or both whose name is equal to, begins with, ends with or contains a text, or files with an extension. Upper and lower case do not matter. Excluding a folder excludes everything in it.

This device does not upload, download or delete excluded files. Copies that already exist stay where they are, here and in the bucket. If you stop excluding a file, it is synced again: a missing copy is downloaded, and if both sides differ, both versions are kept.

Exclusions apply to one device only. A new setup starts with rules for temporary files, `Thumbs.db` and `desktop.ini`, and with a rule for names that begin with a dot, which is switched off. After an update from 0.1.0 there are no rules; **Restore defaults** adds these.

## What to expect

- **Speed:** other devices look for changes every minute.
- **Changed on two devices:** both versions are kept. One becomes a copy named `name (conflict, device, date time).ext`.
- **Edited on one device, deleted on another:** the edited file is kept.
- **Many deletes:** if a sync would delete 20 or more files and over half of all files, it waits until you confirm it on the page or with `sync --confirm`.
- **Replaced and deleted files:** each device keeps its old copy for 30 days in `.s3-sealed-sync/replaced` in the synced folder.
- **Not synced:** links, files over 5 GB, and names that Windows cannot store or that differ only in upper and lower case. The page and `status` list them.

Sync is not a backup: changes and deletes reach all devices.

## Backblaze B2

B2 is not supported yet, and setup does not accept a B2 bucket. Tests on a real bucket in December 2026 found two problems:

- **No conditional writes.** To keep two devices from overwriting each other's changes, this program needs uploads that succeed only if the object is unchanged. B2 answers them with HTTP 501 (Not Implemented).
- **The order of versions can change.** B2 keeps every version of an object, which could have replaced conditional writes. But a version can still be placed before versions that were already listed, in the tests up to 13 seconds later. A change that a device considers saved could then be lost.

What B2 support needs:

- **From B2:** conditional writes (`If-Match` and `If-None-Match` on uploads), or an order of versions that never changes once listed.
- **From this program:** signing requests for the bucket's region, and removing the old versions that B2 keeps and charges for. If B2 does not change, also another way to coordinate devices.

To test B2 again, build the project and run `cargo run --release --example b2_check` for conditional writes, or the same command with `-- order` for the order of versions.

## Files

Settings are in `%APPDATA%\s3-sealed-sync` on Windows and `~/.config/s3-sealed-sync` on Linux. The keys are in Windows Credential Manager or the Linux desktop's keyring, unless you chose a file.

## Build

On Windows, with the Rust GNU toolchain, its `gcc` and `windres` on `PATH`, and the Rust targets `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`:

```
pip install cargo-zigbuild ziglang
python scripts/package.py
```

This writes the archives for all platforms to `dist`.

## License

[MIT](LICENSE). The licenses of the software contained in the programs are in the archives.
