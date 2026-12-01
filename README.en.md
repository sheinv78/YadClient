# YadClient

[Русский](README.md)

YadClient mounts Yandex Disk as a drive letter in Windows Explorer. Open cloud files on demand, create directories, edit, rename and delete files. The Rust client uses WinFsp and the official Yandex Disk REST API.

## Installation

1. Run `YadClient-0.3.5-x64-en-US.exe`. The offline installer includes YadClient and the signed WinFsp installer. Windows may request administrator permission to install the driver the first time. A compatible Disk-O driver can serve the drive when already installed. [Download the English installer](https://github.com/sheinv78/YadClient/releases/download/v0.3.5/YadClient-0.3.5-x64-en-US.exe)
2. Select **Launch** on the final screen, then **Sign in with Yandex**. Approve access in the browser. The release includes the application ClientID and saves the token in Windows Credential Manager.
3. Choose a free drive letter and select **Connect**. Enable **Start when I sign in to Windows** to reconnect on logon.

Closing the window minimizes the app to the system tray. Use its menu to open the drive, pause or exit. The window and tray support Russian and English. The title bar and **About** show the version.

## Why YadClient?

The aim is an always-available cloud drive with a small memory and disk footprint. After mounting the drive, YadClient loads the root listing in the background. It retains recently opened folder listings in a local cache of up to 2 MiB. On reconnect, cached listings are available immediately and are refreshed when you browse them.

Reading a JPEG, TIFF or HEIF header fetches up to 64 KiB. Other formats use an initial block of up to 512 KiB. For sequential reads, YadClient combines adjacent blocks into requests of up to 4 MiB. Recently read ranges are cached on the local disk. The cache uses up to 64 MiB, tracks the cloud file version and is cleared when the drive disconnects. Edited files stay in a separate upload queue until Yandex confirms receipt.

### Tray memory usage

| Metric | YadClient 0.3.5 | Yandex Disk 4.30.3.5933 |
|---|---:|---:|
| Private working set | 10.1 MiB | 16.0 MiB |
| Private committed memory (Private Bytes) | 12.4 MiB | 83.0 MiB |
| Total working set including shared Windows pages | 86.6 MiB | 73.7–73.8 MiB |

YadClient figures are medians of 13 samples taken one second apart while the app was in the tray with the drive mounted and an empty upload queue. Yandex Disk was measured earlier on the same Windows 11 PC, including its `crashpad_handler` process. Other applications can share the same resident Windows pages. [Windows memory counters](https://learn.microsoft.com/en-us/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2)

## File transfers

When you browse an MP3 folder, Explorer shows file names and sizes first. Duration and tags become available once the entire track is in the read cache. You can open or copy any track immediately.

With YadClient 0.3.5, reading a file of about 512 KiB took 0.98 s on the first open after mounting and 5.4 ms on a repeat open. A file of about 8 MiB took 4.35 s and 19.6 ms. Results are medians of three trials and include opening the file, reading all bytes and computing SHA-256. First-read times depend on the connection to Yandex.

Listing a folder containing 81 files took 1.71 s with an empty directory cache and 0.6–0.8 ms across two remounts with the saved cache.

Closing a file queues its contents for upload. YadClient verifies the checksum before retiring the local copy. Failed transfers are retried. Pending files survive a restart and are stored by account under `%LOCALAPPDATA%\YadClient\uploads`. If another device changes the cloud version, the client saves its edits as a separate copy. Opening a cloud-only file requires an internet connection to Yandex. Deleting a cloud file moves it to the Yandex Disk Trash.

## Command line

```powershell
$client = Join-Path $env:LOCALAPPDATA 'Programs\YadClient\yadclient.exe'
& $client login
& $client run Y:
```

Press Ctrl+C to disconnect. Use `background Y:` to start the provider in the background, `status` to check the queue and `stop` to disconnect. Use `autostart Y:` and `autostart-off` to manage console startup. Use `login --token` to enter your own token and `logout` to remove the saved token.

## One application for all users

The build includes the public client ID for **YadClient**. Each user signs in with their own Yandex ID and grants access to their own Disk. The Yandex sign-in page shows the same purple folder and cloud as the YadClient tray icon. YadClient exchanges authorization codes using PKCE with S256. To distribute a build with your own Yandex OAuth application, follow these steps. [Yandex OAuth](https://yandex.com/dev/id/doc/en/codes/code-url)

1. Create an application **For user authorization**. Enter **YadClient** as the service name and upload `assets/yadclient.png` as its icon. Choose the **Web services** platform and register the exact redirect URI `http://127.0.0.1:38651/oauth/callback`. Select the Disk permissions `cloud_api:disk.read`, `cloud_api:disk.write` and `cloud_api:disk.info`. [YadClient icon](assets/yadclient.png) · [Create an application](https://oauth.yandex.ru/client/new/id/) · [Yandex registration guide](https://yandex.com/dev/id/doc/en/register-auth)
2. Copy the public **ClientID** from the app details. In PowerShell, run `$env:YADCLIENT_CLIENT_ID = Read-Host 'Public YadClient client ID'` before `cargo build --release --locked`. Both executables will contain the ID. You can also set this variable at runtime to try a local build.

If the project already uses an application **For API access or debugging**, set `$env:YADCLIENT_REDIRECT_URI = 'https://oauth.yandex.ru/verification_code'` before building. Yandex fixes the redirect URI for this application type. Users enter the code from their browser once when signing in. [API access apps](https://yandex.com/dev/id/doc/en/register-api) · [Yandex confirmation code flow](https://yandex.com/dev/id/doc/en/codes/screen-code)

## Build and test

Building requires Rust for Windows x64 MSVC, Visual Studio C build tools, Windows SDK and .NET SDK 9 or later. The build script checks the WinFsp package hash and signature, extracts its SDK and writes the offline installers to `target/installer`.

```powershell
.\installer\build.ps1
$env:WINFSP_SDK = (Resolve-Path 'target/winfsp-sdk/DYNAMIC').Path
cargo test --locked
cargo test --locked --lib winfsp_volume_reads_writes_and_recovers_unconfirmed_uploads -- --ignored
```

The last test mounts a temporary drive on an unused letter and uses a local test server. It requires a compatible installed driver.

## License

YadClient is available under the [MIT license](LICENSE). WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos. [WinFsp project and license](https://github.com/winfsp/winfsp)
