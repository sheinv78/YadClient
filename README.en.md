# YadClient — Yet Another Disk Client

[Русский](README.md)

![Yandex Disk on Y: and Mail.ru Cloud on O: in File Explorer](yadclient-two-clouds-en.png)

YadClient mounts Yandex Disk (`Y:`) and Mail.ru Cloud (`O:`) as drives in Windows File Explorer. You can connect both at once, copy files between them and edit files in your usual applications. File contents are downloaded as you read them. YadClient uses WinFsp to mount the drives, the Yandex Disk REST API to access Yandex and WebDAV to access Mail.ru Cloud.

## Installation

Download and run **YadClient 0.4.19 for Windows x64**. The offline installer includes the signed WinFsp 2.2.26323 package. Windows may request administrator permission to install the driver. [Download the English installer](https://github.com/sheinv78/YadClient/releases/download/v0.4.19/YadClient-0.4.19-x64-en-US.exe) · [Changelog (in Russian)](CHANGELOG.md) · [All releases](https://github.com/sheinv78/YadClient/releases) · [Build from source](#build-and-test)

### How to update

If you are using 0.4.15 or earlier, download and run the installer above once.

Starting with 0.4.16, YadClient checks for updates once a day while it is running and shows a tray notification when a new version is available. Click the notification or choose **Check for updates** from the **About** window or the tray menu. Select **Update**. YadClient downloads the installer in your selected language, verifies its SHA-256 checksum and opens the setup wizard. If Windows asks you to confirm, select **Run**.

## Connect a drive

Launch YadClient from the final installer screen and open the tab for your provider.

| Tab | Default drive | How to sign in |
|---|---|---|
| Yandex Disk | `Y:` | Select **Sign in with Yandex** and approve access in the browser. |
| Mail.ru Cloud | `O:` | Select **Create password in Mail…** and give the password full access to Cloud (**Полный доступ к Облаку**). Enter your full email address and the app password in YadClient, then select **Sign in**. [Step-by-step guide in Russian](docs/mailru.md) |

After signing in, select **Connect**. Choose a different drive letter if the default is in use. The drive appears under **This PC**. You can also select **Open drive**. To connect the other provider, repeat these steps on its tab. Credentials are stored in Windows Credential Manager.

Each tab shows its drive letter and connection status. **Pause** disconnects the selected drive. Closing the window minimizes it to the system tray. Right-click the tray icon to see the status of both drives. You can open, pause or connect either drive from this menu regardless of which tab is selected. Language and startup settings apply to the whole app. To reconnect at the next Windows sign-in, enable **Start when I sign in to Windows** and leave the drives you want connected. The window and tray support Russian and English. The title bar and **About** show the version.

## Why YadClient?

The aim is an always-available cloud drive with a small memory and disk footprint. After mounting the drive, YadClient loads the root listing in the background. It retains recently opened folder listings in a local cache of up to 2 MiB. On reconnect, cached listings are available immediately and are refreshed when you browse them.

When the provider supplies a reliable file version identifier, YadClient caches recently read blocks on the local disk. A short read at the beginning of a file fetches up to 64 KiB. A read of at least 64 KiB from the start can fetch the first 512 KiB in one request. For sequential reads, YadClient combines adjacent blocks into requests of up to 4 MiB. The cache uses up to 64 MiB per mounted drive and is cleared when the drive disconnects. For files without a reliable version identifier, YadClient also groups small reads. It reuses these blocks only within the same open file handle. Reopening the file fetches fresh data from the cloud.

### Tray memory usage

**10.0 MiB of private RAM** for the YadClient 0.4.7 process (`yadclient-gui.exe`) with both Yandex Disk (`Y:`) and Mail.ru Cloud (`O:`) mounted. The window was hidden in the tray. Each figure is the median of 13 samples taken one second apart on one Windows 11 PC.

| Windows metric | Value | What it counts |
|---|---:|---|
| Private working set | 10.0 MiB | Physical memory pages exclusive to the process |
| Private Bytes | 13.4 MiB | Memory Windows has committed to the process for private use. Some pages may be outside RAM |
| Total working set | 82.0 MiB | All resident pages in the process, including shareable pages such as library code |

One physical page can appear in the working sets of several processes. The three counters overlap. These measurements cover the client process only and exclude the WinFsp driver and File Explorer. [Windows memory counters](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2)

## File transfers

When you browse a folder, Explorer gets names and sizes from the directory listing. In 0.4.5 the same rule applies on both drives to all file types, including files without an extension. While reading the file requires data from the cloud, YadClient sets the Windows attribute `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`. Explorer can then defer reading track duration or image dimensions and may show a generic icon instead of a thumbnail. You can open or copy the file immediately.

YadClient clears the attribute once every block of the current file version is cached. Empty files and local edits awaiting upload also have the attribute cleared. In a Windows check, a 703,772-byte photo on Yandex Disk had the attribute before reading. It cleared after the application read the entire file.

With YadClient 0.3.5, reading a file of about 512 KiB took 0.98 s on the first open after mounting and 5.4 ms on a repeat open. A file of about 8 MiB took 4.35 s and 19.6 ms. Results are medians of three trials and include opening the file, reading all bytes and computing SHA-256. First-read times depend on the connection to Yandex.

Listing a folder containing 81 files took 1.71 s with an empty directory cache and 0.6–0.8 ms across two remounts with the saved cache.

Closing a file queues its contents for upload. YadClient verifies the checksum before retiring the local copy. Failed transfers are retried. Pending files survive a restart and are stored by account under `%LOCALAPPDATA%\YadClient\uploads` for Yandex or `%LOCALAPPDATA%\YadClient\Mail\uploads` for Mail.ru. If another device changes the cloud version, the client saves its edits as a separate copy.

Yandex Disk sets a limit of 40 REST API requests per second. Copying, deleting, and browsing folders share one request queue in the client. Requests for upload and download links and operation status checks all count toward the limit. File transfers over those links can continue in parallel. On HTTP 429, the client reduces the request rate, honors `Retry-After`, and gradually returns to the original rate after successful responses. [Section 2.2 of the Yandex Disk API Terms of Use](https://yandex.ru/legal/disk_api/en/)

When you delete multiple files, the client records the requests on disk and processes them in parallel. A file can disappear from Explorer before the cloud confirms deletion. Removing its parent folder waits for confirmation. If the server refuses a deletion, the client shows an error and refreshes the listing. Yandex Disk moves deleted files to its Trash. For Mail.ru, the client sends a WebDAV `DELETE` request.

When a Mail.ru file has no strong version identifier, edits are saved as a separate copy. If Mail.ru does not report free space over WebDAV, Explorer displays the space available for the local upload queue. The service enforces account quotas on upload.

### Folder deletion on Yandex Disk

Each run used a fresh copy of the same folder on one Yandex Disk account. It contained 118 files in a tree with 5 subdirectories (37.3 MB). Timing started when recursive deletion began on the WinFsp drive and stopped when the Windows call returned. After each successful run, the test used the API to confirm the copy was gone and verified the original files' sizes and MD5 checksums.

| Build | Deletion time |
|---|---:|
| 0.4.18, sequential deletion | 199.56 s |
| Test build, 4 background workers | 55.80 s |
| Test build, 12 background workers | 37.87 s |
| 0.4.19 candidate, 12 workers and shared request rate limiter | **39.32 s** |

Each configuration was timed once. The first three runs preceded the shared request rate limiter. With 24 workers and no shared limiter, Yandex returned HTTP 429 and the deletion stopped early.

There were no concurrent file edits during the 0.4.19 candidate run. The Windows call returned in 39.32 s, a 5.1× speedup over 0.4.18. The Yandex API confirmed the folder was gone 39.66 s after deletion began.

## Command line

```powershell
$client = Join-Path $env:LOCALAPPDATA 'Programs\YadClient\yadclient.exe'
& $client login
& $client run Y:
```

Press Ctrl+C to disconnect. Use `background Y:` to start the provider in the background, `status` to check the queue and `stop` to disconnect. Use `autostart Y:` and `autostart-off` to manage console startup. Use `login --token` to enter your own token and `logout` to remove the saved token.

For Mail.ru Cloud, add `mail` before the command. The password prompt hides input. The first `mail run` defaults to `O:`. Later runs use the saved drive letter.

```powershell
& $client mail login user@mail.ru
& $client mail run
```

## One application for all users

The build includes the public client ID for **YadClient**. Each user signs in with their own Yandex ID and grants access to their own Disk. The Yandex sign-in page shows the same purple folder and cloud as the YadClient tray icon. YadClient exchanges authorization codes using PKCE with S256. To distribute a build with your own Yandex OAuth application, follow these steps. [Yandex OAuth](https://yandex.com/dev/id/doc/en/codes/code-url)

1. Create an application **For user authorization**. Enter **YadClient** as the service name and upload `assets/yadclient.png` as its icon. Choose the **Web services** platform and register the exact redirect URI `http://127.0.0.1:38651/oauth/callback`. Select the Disk permissions `cloud_api:disk.read`, `cloud_api:disk.write` and `cloud_api:disk.info`. [YadClient icon](assets/yadclient.png) · [Create an application](https://oauth.yandex.ru/client/new/id/) · [Yandex registration guide](https://yandex.com/dev/id/doc/en/register-auth)
2. Copy the public **ClientID** from the app details. In PowerShell, run `$env:YADCLIENT_CLIENT_ID = Read-Host 'Public YadClient client ID'` before `cargo build --release --locked`. Both executables will contain the ID. You can also set this variable at runtime to try a local build.

If the project already uses an application **For API access or debugging**, set `$env:YADCLIENT_REDIRECT_URI = 'https://oauth.yandex.ru/verification_code'` before building. Yandex fixes the redirect URI for this application type. Users enter the code from their browser once when signing in. [API access apps](https://yandex.com/dev/id/doc/en/register-api) · [Yandex confirmation code flow](https://yandex.com/dev/id/doc/en/codes/screen-code)

## Cloud modules

The installer includes built-in modules for Yandex Disk and Mail.ru Cloud. Each module provides its sign-in method and implements the file operations interface. The application manages WinFsp drives, caching, the upload queue and the desktop interface. Each cloud has its own storage directory and credentials. [Module interface and registry](src/provider.rs)

## Build and test

Building requires Rust for Windows x64 MSVC, Visual Studio C build tools, Windows SDK and .NET SDK 9 or later. The build script checks the WinFsp package hash and signature, extracts its SDK and writes the offline installers to `target/installer`.

```powershell
.\installer\build.ps1
$env:WINFSP_SDK = (Resolve-Path 'target/winfsp-sdk/DYNAMIC').Path
cargo test --locked
cargo test --locked --lib winfsp_volume_reads_writes_and_recovers_unconfirmed_uploads -- --ignored
cargo test --locked --lib mail_drive_reads_and_writes_through_windows -- --ignored
```

The last two tests mount temporary drives on unused letters and use local test servers. Both require an installed WinFsp driver.

## License

YadClient is available under the [MIT license](LICENSE). WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos. [WinFsp project and license](https://github.com/winfsp/winfsp)
