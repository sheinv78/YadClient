# YadClient

[Русский](README.md)

YadClient connects Yandex Disk to a separate folder in Windows File Explorer. You can browse names and file sizes immediately and download file contents by opening them. Create, edit, move, rename or delete files in that folder to sync your changes back to Yandex Disk. The client is written in Rust and uses the Windows Cloud Files API and the Yandex Disk REST API. [Windows Cloud Files API](https://learn.microsoft.com/en-us/windows/win32/cfapi/build-a-cloud-file-sync-engine) · [Yandex Disk REST API](https://yandex.ru/dev/yandex-360/disk/rest/ru/)

## Connect your folder

Use Windows 10 version 1709 or later, or Windows 11, and a local NTFS volume. Choose an empty folder or enter a new path. If you also use the official Yandex Disk client, choose a separate folder for YadClient.

1. Build the client using the commands below and run `target\release\yadclient-gui.exe`. Its window opens and a tray icon appears near the clock. Windows may put the icon under **Show hidden icons**.
2. Select **Create application** if you need a client ID. On Yandex's registration page, choose **For API access or debugging**, enter an application name and contact email, and select the Disk permissions `cloud_api:disk.read`, `cloud_api:disk.write` and `cloud_api:disk.info`. Yandex supplies the redirect address for this application type. Create the application and copy the **ClientID** from its details. [Register an application](https://oauth.yandex.ru/client/new/) · [Yandex registration guide](https://yandex.com/dev/id/doc/en/register-api)
3. Enter the client ID in YadClient and select **Sign in**. Grant access in your browser and enter the confirmation code back in YadClient. To use an existing OAuth token, select **Enter token**. YadClient checks access and saves the token in Windows Credential Manager. [Yandex confirmation code flow](https://yandex.com/dev/id/doc/en/codes/screen-code)
4. Choose a folder and select **Connect**. A new profile suggests **My Disk** or **Мой Диск** under your Windows user folder, depending on your Windows display language. Select **Open folder** to browse it.

Use the **Language** list to choose **English**, **Русский** or **Windows default**. Windows default selects Russian for a Russian display language and English otherwise. The window and tray menu switch immediately, including during sign-in. The command-line help, sign-in prompts and status output use the saved preference the next time you run a command. Switching languages preserves the folder path.

Closing the window keeps the client running in the system tray. Click the icon to open the window, or right-click it for sync status, the folder, pause, resume and exit. Pausing or exiting allows the current operation to finish. The next launch remembers the folder and whether sync was active.

## Use PowerShell

```powershell
$client = (Resolve-Path .\target\release\yadclient.exe).Path
$clientId = Read-Host 'Yandex application client ID'
& $client login $clientId
$folder = Join-Path $env:USERPROFILE 'My Disk'
& $client run $folder
```

`run` stays in the foreground until you press Ctrl+C. The first directory scan can take time on a large Disk. Use `login` without a client ID to enter an existing token at a hidden prompt. The `YADISK_TOKEN` environment variable takes precedence over a saved token. If access expires or is revoked, sign in again and restart the client. Use `gui` to open the desktop window and `--help` to list all commands.

### Background sync

After stopping the foreground client, you can start it in the background and enable startup when you sign in to Windows.

```powershell
& $client background $folder
& $client autostart $folder
& $client status $folder
```

`status` reports whether the provider is running and shows pending changes and any queued upload. The background log is at `%LOCALAPPDATA%\YadClient\client.log`. Automatic startup uses the current executable path. Use `stop` to stop the provider and `autostart-off` to disable startup.

Check the queue with `status` before using `detach` to unregister a stopped folder. Windows converts fully downloaded files to regular files and removes local placeholders for online-only files. Use `logout` to delete the saved token from Windows Credential Manager. [Windows sync root removal](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/nf-cfapi-cfunregistersyncroot)

## Sync behavior

- Local file notifications wake the client when you save, rename or delete a file. Related events from a single save are processed together.
- For remote changes, the client checks the Disk revision roughly every 15 seconds and scans the directory tree when it changes. When the API omits the revision, the client scans about once a minute. With revisions available it also performs a full scan every 15 minutes.
- You can edit downloaded files and create files offline. The client saves the sync journal and pending upload under `%LOCALAPPDATA%\YadClient\state` and reconciles changes after reconnecting, including moves and deletions made while stopped. An online-only file needs a connection the first time you open it.
- If you pinned a file using **Always keep on this device** and an update from the cloud is pending, unpin the file so the client can replace its cached copy. [Windows placeholder update rules](https://learn.microsoft.com/en-us/windows/win32/api/cfapi/nf-cfapi-cfupdateplaceholder)
- When replacing an existing file, the client stages the new version, verifies its MD5, moves the previous version to Disk Trash, then renames the upload. Concurrent edits preserve both versions. The local copy has `conflict` or `конфликт` in its name. Replacing a file needs temporary cloud space, and items in Trash continue to count against your quota. [Yandex Disk conditional deletion](https://yandex.ru/dev/yandex-360/disk/rest/ru/reference/delete)
- Deleting a synced file in Explorer moves it to Yandex Disk Trash. Network errors, quota limits and interrupted uploads keep local work pending for a retry.
- The client skips symbolic links and Windows junctions. It assigns distinct local names for names Windows cannot represent and for names that differ only by case.

## Build and test

Install the Rust MSVC toolchain and the Windows SDK with the `rc.exe` resource compiler. The release build writes both the desktop client and the console executable to `target\release`.

```powershell
cargo build --release --locked
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked -- --include-ignored
```

The Windows integration tests register temporary NTFS folders under `target\cf-tests` and use a local test server for the Disk API. They exercise on-demand reads, local change notifications, remote revisions, fallback scanning and transfers in both directions. The desktop test opens a window and registers a tray icon under an isolated profile.

## License

YadClient is available under the [MIT License](LICENSE).
