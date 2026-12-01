# YadClient

[Русский](README.md)

YadClient connects Yandex Disk to a separate folder in Windows File Explorer. You can browse names and file sizes immediately and download file contents by opening them. Create, edit, move, rename or delete files in that folder to sync your changes back to Yandex Disk. The client is written in Rust and uses the Windows Cloud Files API and the Yandex Disk REST API. [Windows Cloud Files API](https://learn.microsoft.com/en-us/windows/win32/cfapi/build-a-cloud-file-sync-engine) · [Yandex Disk REST API](https://yandex.ru/dev/yandex-360/disk/rest/ru/)

## Why YadClient?

I wanted to choose where my Yandex Disk folder lives, edit files directly from File Explorer, and leave sync running all day. Between edits the client is just waiting for changes, so its idle memory use matters.

On one Windows 11 PC, YadClient used **64% less private RAM** than the official Yandex Disk client. YadClient had the larger total working set.

| Idle memory, MiB | YadClient 0.1.0 | Yandex Disk 4.30.3.5933 |
|---|---:|---:|
| Private pages resident in RAM | 6.9 | 18.9 |
| Private committed memory, including pages outside RAM | 8.6 | 83.1 |
| Total working set, including shared pages in RAM | 99.6 | 76.4 |

<details>
<summary>Measurement conditions and how to repeat the comparison</summary>

Measured on December 1, 2026, on Windows 11 x64, build 26300.10075. Both clients were connected to the same Disk and waiting for changes. When sampling began, YadClient had been running for 7 minutes and the official client for 4 days and 6 hours. YadClient was built in `release` mode from commit `9704f72`.

I sampled both clients with `GetProcessMemoryInfo` every 5 seconds for 2 minutes and summed the readings across each client's processes at each step. The table shows the median of the 25 totals for each metric. YadClient ran one process, `yadclient-gui.exe`. Yandex Disk ran `YandexDisk4.exe` and its child process `crashpad_handler.exe`.

To repeat the measurement, select the `Working Set - Private`, `Private Bytes`, and `Working Set` counters in the `Process` group in Windows Performance Monitor (`perfmon`). Use the parent process ID to identify Yandex Disk’s child process. The total working set includes shared library pages that can be counted in more than one process. [Windows memory counter definitions](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2)

</details>

## Connect your folder

Use Windows 10 version 1709 or later, or Windows 11, and a local NTFS volume. Choose an empty folder or enter a new path. If you also use the official Yandex Disk client, choose a separate folder for YadClient.

1. Build the client using the commands below and run `target\release\yadclient-gui.exe`. Its window opens and a tray icon appears near the clock. Windows may put the icon under **Show hidden icons**.
2. Select **Sign in with Yandex**. Choose your account in the browser and allow YadClient to access your Disk. Sign-in completes automatically after you grant access. The client saves the token in Windows Credential Manager for your Windows account. [Yandex browser authorization](https://yandex.com/dev/id/doc/en/codes/code-url)
3. Choose a folder and select **Connect**. A new profile suggests **My Disk** or **Мой Диск** under your Windows user folder, depending on your Windows display language. Select **Open folder** to browse it.

File Explorer shows the selected folder under its own name with the YadClient icon in the navigation pane. In **Details** view, the **Status** column shows a cloud for an online-only file, a check mark for a local copy, and arrows for changes waiting to sync. If the folder was already connected, it appears in the navigation pane the next time sync starts.

Right-click a file and select **Always keep on this device** to download it for offline use. **Free up space** removes the local copy after the file has synced. Opening it again downloads it from Disk.

If you see **Yandex application client ID**, the build has no shared application configured. Enter the client ID of your own screen-code application or select **Enter token**. [Configure a distribution build](#one-application-for-all-users)

Use the **Language** list to choose **English**, **Русский** or **Windows default**. Windows default selects Russian for a Russian display language and English otherwise. The window and tray menu switch immediately, including during sign-in. The command-line help, sign-in prompts and status output use the saved preference the next time you run a command. Switching languages preserves the folder path.

Closing the window keeps the client running in the system tray. Click the icon to open the window, or right-click it for sync status, the folder, pause, resume and exit. Pausing or exiting allows the current operation to finish. The next launch remembers the folder and whether sync was active.

## Use PowerShell

```powershell
$client = (Resolve-Path .\target\release\yadclient.exe).Path
& $client login
$folder = Join-Path $env:USERPROFILE 'My Disk'
& $client run $folder
```

In a build without a shared client ID, `login` prompts for a token with input hidden.

`run` stays in the foreground until you press Ctrl+C. The first directory scan can take time on a large Disk. Use `login --token` to enter an existing token at a hidden prompt or `login <ClientID>` to use your own screen-code application. Redirected standard input for `login` still accepts a token. The `YADISK_TOKEN` environment variable takes precedence over a saved token for sync. If access expires or is revoked, sign in again and restart the client. Use `gui` to open the desktop window and `--help` to list all commands.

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

## One application for all users

The build includes the public client ID for **YadClient**. Each user signs in with their own Yandex ID and grants access to their own Disk. The Yandex sign-in page shows the same purple folder and cloud as the YadClient tray icon. YadClient exchanges authorization codes using PKCE with S256. To distribute a build with your own Yandex OAuth application, follow these steps. [Yandex OAuth](https://yandex.com/dev/id/doc/en/codes/code-url)

1. Create an application **For user authorization**. Enter **YadClient** as the service name and upload `assets/yadclient.png` as its icon. Choose the **Web services** platform and register the exact redirect URI `http://127.0.0.1:38651/oauth/callback`. Select the Disk permissions `cloud_api:disk.read`, `cloud_api:disk.write` and `cloud_api:disk.info`. [YadClient icon](assets/yadclient.png) · [Create an application](https://oauth.yandex.ru/client/new/id/) · [Yandex registration guide](https://yandex.com/dev/id/doc/en/register-auth)
2. Copy the public **ClientID** from the app details. In PowerShell, run `$env:YADCLIENT_CLIENT_ID = Read-Host 'Public YadClient client ID'` before `cargo build --release --locked`. Both executables will contain the ID. You can also set this variable at runtime to try a local build.

If the project already uses an application **For API access or debugging**, set `$env:YADCLIENT_REDIRECT_URI = 'https://oauth.yandex.ru/verification_code'` before building. Yandex fixes the redirect URI for this application type. Users enter the code from their browser once when signing in. [API access apps](https://yandex.com/dev/id/doc/en/register-api) · [Yandex confirmation code flow](https://yandex.com/dev/id/doc/en/codes/screen-code)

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
