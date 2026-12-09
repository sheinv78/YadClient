param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$Log,
    [Parameter(Mandatory)][bool]$Launch,
    [int]$ReplacingProcessId = 0,
    [string]$FromClientToVersion
)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace YadClientTest -Name SetupWindow -MemberDefinition @'
public delegate bool EnumWindow(IntPtr window, IntPtr context);
[StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
[DllImport("user32")] public static extern IntPtr GetAncestor(IntPtr window, uint flags);
[DllImport("user32")] public static extern bool GetWindowRect(IntPtr window, out Rect bounds);
[DllImport("user32")] public static extern uint GetDpiForWindow(IntPtr window);
[StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
[DllImport("user32")] public static extern bool SetForegroundWindow(IntPtr window);
[DllImport("user32")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32")] public static extern IntPtr WindowFromPoint(Point point);
[DllImport("user32")] public static extern void mouse_event(uint flags, uint x, uint y, uint data, UIntPtr extra);
[DllImport("user32")] public static extern bool PrintWindow(IntPtr window, IntPtr dc, uint flags);
[DllImport("user32")] static extern bool EnumWindows(EnumWindow callback, IntPtr context);
[DllImport("user32")] static extern bool EnumChildWindows(IntPtr parent, EnumWindow callback, IntPtr context);
[DllImport("user32")] static extern uint GetWindowThreadProcessId(IntPtr window, out int process);
[DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr window, System.Text.StringBuilder text, int length);
[DllImport("user32", CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr window, System.Text.StringBuilder text, int length);
[DllImport("user32", CharSet=CharSet.Unicode)] static extern IntPtr SendMessageTimeout(IntPtr window, uint message, IntPtr count, System.Text.StringBuilder text, uint flags, uint timeout, out IntPtr result);
[DllImport("user32")] static extern int GetWindowLong(IntPtr window, int index);
[DllImport("user32")] static extern bool IsWindowEnabled(IntPtr window);
[DllImport("user32")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr wp, IntPtr lp);
[DllImport("user32")] public static extern IntPtr SendMessage(IntPtr window, uint message, IntPtr wp, IntPtr lp);
public sealed class Button {
    public IntPtr Handle;
    public string Name;
    public bool Checkbox;
    public bool Enabled;
}
public static Button[] Buttons(int process, string processName) {
    var found = new System.Collections.Generic.List<Button>();
    var text = new System.Text.StringBuilder(512);
    EnumWindows((root, _) => {
        int pid; GetWindowThreadProcessId(root, out pid);
        GetWindowText(root, text, text.Capacity);
        if (pid != process && (text.ToString().IndexOf("YadClient", StringComparison.OrdinalIgnoreCase) < 0 ||
            !System.Diagnostics.Process.GetProcessById(pid).ProcessName.Equals(processName, StringComparison.OrdinalIgnoreCase))) return true;
        EnumChildWindows(root, (item, unused) => {
            GetClassName(item, text, text.Capacity);
            int style = GetWindowLong(item, -16);
            if (!text.ToString().Equals("Button", StringComparison.OrdinalIgnoreCase) || (style & 0x10000000) == 0) return true;
            IntPtr result;
            SendMessageTimeout(item, 13, (IntPtr)text.Capacity, text, 2, 500, out result);
            int type = style & 15;
            found.Add(new Button { Handle = item, Name = text.ToString().Replace("&", ""),
                Checkbox = type == 2 || type == 3 || type == 5 || type == 6, Enabled = IsWindowEnabled(item) });
            return true;
        }, IntPtr.Zero);
        return true;
    }, IntPtr.Zero);
    return found.ToArray();
}
public static string[] VisibleText(int process) {
    var lines = new System.Collections.Generic.List<string>();
    var text = new System.Text.StringBuilder(512);
    EnumWindows((root, _) => {
        int pid; GetWindowThreadProcessId(root, out pid);
        if (pid != process) return true;
        GetWindowText(root, text, text.Capacity);
        lines.Add(text.ToString());
        EnumChildWindows(root, (item, unused) => {
            GetClassName(item, text, text.Capacity);
            if (text.ToString() != "Static" && text.ToString() != "Button") return true;
            if ((GetWindowLong(item, -16) & 0x10000000) == 0) return true;
            IntPtr result;
            SendMessageTimeout(item, 13, (IntPtr)text.Capacity, text, 2, 300, out result);
            if (text.Length > 0) lines.Add(text.ToString());
            return true;
        }, IntPtr.Zero);
        return true;
    }, IntPtr.Zero);
    return lines.ToArray();
}
'@
$expectedGui = [IO.Path]::Combine([Environment]::GetFolderPath('LocalApplicationData'), 'Programs', 'YadClient', 'yadclient-gui.exe')
$previous = @(Get-Process yadclient-gui -ErrorAction SilentlyContinue)
if ($ReplacingProcessId) {
    if (!$Launch -or $previous.Count -ne 1 -or $previous[0].Id -ne $ReplacingProcessId -or $previous[0].Path -ne $expectedGui) {
        throw 'Expected one running desktop client from the previous test installation.'
    }
} elseif ((Test-Path -LiteralPath $expectedGui) -or $previous.Count) {
    throw 'Interactive setup must be tested in a clean Windows profile.'
}
$bundle = [IO.Path]::GetExtension($Package) -ieq '.exe'
$start = [Diagnostics.ProcessStartInfo]::new()
$start.UseShellExecute = $false
if ($bundle) {
    $start.FileName = $Package
    # В WiX 5 интерфейс комплекта выполняется в отдельном процессе.
    $processName = 'wixstdba'
    foreach ($argument in '/norestart', '/log', $Log) { $start.ArgumentList.Add($argument) }
} else {
    $start.FileName = 'msiexec.exe'
    $processName = 'msiexec'
    foreach ($argument in '/i', $Package, '/norestart', '/l*v', $Log) { $start.ArgumentList.Add($argument) }
}
$interactive = if ($FromClientToVersion) { Get-Process -Id $ReplacingProcessId } else { [Diagnostics.Process]::Start($start) }
function Find-Control([string]$Type, [string]$Pattern) {
    $deadline = [DateTime]::UtcNow.AddSeconds(55)
    do {
        $buttons = [YadClientTest.SetupWindow]::Buttons($interactive.Id, $processName)
        foreach ($control in $buttons) {
            if ($control.Enabled -and $control.Checkbox -eq ($Type -eq 'CheckBox') -and $control.Name -match $Pattern) {
                return $control.Handle
            }
        }
        if ($interactive.HasExited) { throw "The installer exited before $Pattern appeared." }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "Installer control was not found: $Type $Pattern. Buttons: $($buttons.Name -join ', ')."
}

function Press-Control([IntPtr]$Handle) {
    if (![YadClientTest.SetupWindow]::PostMessage($Handle, 0xF5, [IntPtr]::Zero, [IntPtr]::Zero)) {
        throw 'Could not click the installer control.'
    }
}

function Get-Bounds([IntPtr]$Handle) {
    $bounds = [YadClientTest.SetupWindow+Rect]::new()
    if (![YadClientTest.SetupWindow]::GetWindowRect($Handle, [ref]$bounds)) { throw 'Missing window bounds.' }
    return $bounds
}

function Test-LaunchButton([IntPtr]$Button, [IntPtr]$Close, [string]$Caption) {
    Add-Type -AssemblyName System.Drawing
    $window = [YadClientTest.SetupWindow]::GetAncestor($Button, 2)
    $frame = Get-Bounds $window
    $bounds = Get-Bounds $Button
    $neighbor = Get-Bounds $Close
    $scale = [YadClientTest.SetupWindow]::GetDpiForWindow($Button) / 96.0
    $image = [Drawing.Bitmap]::new($frame.Right - $frame.Left, $frame.Bottom - $frame.Top)
    $graphics = [Drawing.Graphics]::FromImage($image)
    $font = [Drawing.Font]::new('Segoe UI', [float](12 * $scale), [Drawing.GraphicsUnit]::Pixel)
    try {
        $dc = $graphics.GetHdc()
        try { $painted = [YadClientTest.SetupWindow]::PrintWindow($window, $dc, 2) }
        finally { $graphics.ReleaseHdc($dc) }
        if (!$painted) { throw 'Cannot capture the final installer page.' }
        $image.Save([IO.Path]::ChangeExtension($Log, 'png'), [Drawing.Imaging.ImageFormat]::Png)
        $width = $bounds.Right - $bounds.Left
        $minimum = [math]::Ceiling($graphics.MeasureString($Caption, $font).Width + 12 * $scale)
        $gap = $neighbor.Left - $bounds.Right
        Write-Host "$Caption — button ${width}px, minimum ${minimum}px, gap ${gap}px."
        if ($width -lt $minimum -or $bounds.Left -lt $frame.Left -or $gap -lt 4 * $scale) {
            throw 'The launch caption is clipped or its button overlaps the adjacent control.'
        }
    } finally { $font.Dispose(); $graphics.Dispose(); $image.Dispose() }
}

try {
    if ($FromClientToVersion) {
        $processName = $interactive.ProcessName
        Press-Control (Find-Control Button '^About$')
        Press-Control (Find-Control Button '^Check for updates$')
        Press-Control (Find-Control Button '^Update$')
        $deadline = [DateTime]::UtcNow.AddMinutes(3)
        $download = Join-Path $env:LOCALAPPDATA 'YadClient/updates/YadClient-setup.exe'
        $release = Invoke-RestMethod "https://api.github.com/repos/sheinv78/YadClient/releases/tags/v$FromClientToVersion"
        $asset = @($release.assets | Where-Object name -ceq $Package)
        if ($asset.Count -ne 1 -or $asset[0].digest -notmatch '^sha256:[0-9a-f]{64}$') {
            throw 'Cannot verify the published installer in the Windows confirmation dialog.'
        }
        $confirmations = 0
        $downloadClicks = 1
        $lastClick = [DateTime]::UtcNow
        do {
            $setupProcess = Get-Process 'YadClient-setup' -ErrorAction SilentlyContinue | Where-Object Path -eq $download | Select-Object -First 1
            if ($setupProcess) { break }
            if ($downloadClicks -lt 3 -and ([DateTime]::UtcNow - $lastClick).TotalSeconds -ge 5 -and !(Test-Path -LiteralPath $download)) {
                $offer = [YadClientTest.SetupWindow]::Buttons($interactive.Id, $processName) |
                    Where-Object { $_.Enabled -and $_.Name -ceq 'Update' } | Select-Object -First 1
                if ($offer) {
                    Press-Control $offer.Handle
                    $downloadClicks++
                    $lastClick = [DateTime]::UtcNow
                }
            }
            # Burn может передать управление интерфейсу в кэше Windows Installer.
            if (Test-Path -LiteralPath $download) {
                $wizard = Get-Process wixstdba -ErrorAction SilentlyContinue |
                    Where-Object { $_.StartTime -ge $interactive.StartTime -and $_.MainWindowTitle -like '*YadClient*' } |
                    Select-Object -First 1
                if ($wizard) {
                    if (('sha256:' + (Get-FileHash -LiteralPath $download).Hash.ToLowerInvariant()) -cne $asset[0].digest) {
                        throw 'Downloaded installer differs from the release.'
                    }
                    $setupProcess = $wizard
                    break
                }
            }
            if (([DateTime]::UtcNow - $lastClick).TotalSeconds -ge 3 -and (Test-Path -LiteralPath $download)) {
                # Windows может запросить подтверждение открытия файла с меткой интернет-зоны.
                $runButton = [YadClientTest.SetupWindow]::Buttons($interactive.Id, $processName) |
                    Where-Object { $_.Enabled -and $_.Name -in 'Run','Запустить' } | Select-Object -First 1
                if ($runButton -and $confirmations -lt 3) {
                    $digest = 'sha256:' + (Get-FileHash -LiteralPath $download).Hash.ToLowerInvariant()
                    if ($digest -cne $asset[0].digest) { throw 'Downloaded installer differs from the release.' }
                    if ($env:YADCLIENT_TEST_RUNNER -ne 'github-hosted') { throw 'Use an isolated GitHub runner for the Windows prompt.' }
                    $dialog = [YadClientTest.SetupWindow]::GetAncestor($runButton.Handle, 2)
                    [void][YadClientTest.SetupWindow]::SetForegroundWindow($dialog)
                    $rect = Get-Bounds $runButton.Handle
                    $point = [YadClientTest.SetupWindow+Point]::new()
                    $point.X = [int](($rect.Left + $rect.Right) / 2)
                    $point.Y = [int](($rect.Top + $rect.Bottom) / 2)
                    if (![YadClientTest.SetupWindow]::SetCursorPos($point.X, $point.Y) -or
                        [YadClientTest.SetupWindow]::WindowFromPoint($point) -ne $runButton.Handle) { throw 'Cannot reach the Windows confirmation button.' }
                    [YadClientTest.SetupWindow]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero)
                    [YadClientTest.SetupWindow]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
                    $confirmations++
                    $lastClick = [DateTime]::UtcNow
                    Write-Host 'Confirmed the Windows prompt for the verified release installer.'
                }
            }
            Start-Sleep -Milliseconds 150
        } while ([DateTime]::UtcNow -lt $deadline)
        if (!$setupProcess) {
            $dialogs = [YadClientTest.SetupWindow]::VisibleText($interactive.Id) -join ' | '
            $size = if (Test-Path -LiteralPath $download) { (Get-Item -LiteralPath $download).Length } else { 0 }
            $processes = @(Get-Process wixstdba,YadClient-setup -ErrorAction SilentlyContinue | ForEach-Object { "$($_.Name) $($_.Path)" }) -join ', '
            throw "Installer did not start. Downloaded bytes: $size. Windows confirmations: $confirmations. Setup processes: [$processes]. Client dialogs: $dialogs"
        }
        $interactive = $setupProcess
        # Get-Process теряет код выхода завершившегося процесса, если дескриптор ещё не был открыт.
        $null = $interactive.Handle
        $processName = 'wixstdba'
    }
    $license = Find-Control CheckBox '(license|лиценз)'
    if ([YadClientTest.SetupWindow]::SendMessage($license, 0xF0, [IntPtr]::Zero, [IntPtr]::Zero).ToInt32() -ne 1) {
        Press-Control $license
    }
    $install = if ($bundle -and $ReplacingProcessId) { '^(Update|Обновить)$' } else { '^(Install|Установить)$' }
    Press-Control (Find-Control Button $install)
    $english = $Package -like '*-en-US.*'
    if ($bundle) {
        $caption = if ($english) { 'Launch' } else { 'Запустить YadClient' }
        $button = Find-Control Button ('^' + [regex]::Escape($caption) + '$')
        $close = Find-Control Button '^(Close|Закрыть)$'
        Test-LaunchButton $button $close $caption
        if ($Launch) { Press-Control $button } else { Press-Control $close }
    } else {
        $label = if ($english) { '^Launch YadClient$' } else { '^Запустить YadClient$' }
        $choice = Find-Control CheckBox $label
        if ([YadClientTest.SetupWindow]::SendMessage($choice, 0xF0, [IntPtr]::Zero, [IntPtr]::Zero).ToInt32() -ne 1) {
            throw 'Launching the desktop client must be checked by default.'
        }
        if (!$Launch) { Press-Control $choice }
        Press-Control (Find-Control Button '^(Finish|Готово|Завершить)$')
    }
    if (!$interactive.WaitForExit(60000)) { throw "Interactive setup is still running (PID $($interactive.Id))." }
    if ($interactive.ExitCode -ne 0) { throw "Interactive setup returned [$($interactive.ExitCode)]." }
    $timeout = if ($Launch) { 15 } else { 2 }
    $deadline = [DateTime]::UtcNow.AddSeconds($timeout)
    do {
        $apps = @(Get-Process yadclient-gui -ErrorAction SilentlyContinue)
        if ($Launch -and $apps.Count -eq 1 -and $apps[0].MainWindowTitle -like 'YadClient — *') { break }
        if (!$Launch -and $apps.Count) { throw 'Setup launched the app with its checkbox cleared.' }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    if ($Launch -and ($apps.Count -ne 1 -or $apps[0].MainWindowTitle -notlike 'YadClient — *')) {
        throw 'Setup did not open the desktop window.'
    }
    if ($ReplacingProcessId -and $apps[0].Id -eq $ReplacingProcessId) {
        throw 'The old desktop client still owns the installed executable.'
    }
    if ($FromClientToVersion) {
        if ($apps[0].Path -ne $expectedGui -or !$apps[0].MainWindowTitle.EndsWith("($FromClientToVersion)")) {
            throw "Unexpected desktop after updating: $($apps[0].Path) $($apps[0].MainWindowTitle)"
        }
        $installer = New-Object -ComObject WindowsInstaller.Installer
        $products = @($installer.RelatedProducts('{B46BBDA0-C4D4-4261-8DE2-AEA03166750E}'))
        if ($products.Count -ne 1 -or $installer.ProductInfo($products[0], 'VersionString') -ne $FromClientToVersion) {
            throw "Windows Installer did not register a single YadClient $FromClientToVersion installation."
        }
    }
} finally {
    if (!$interactive.HasExited) { $interactive.Kill(); $interactive.WaitForExit() }
    $interactive.Dispose()
    # Сценарий вызывается только из проверки в чистом профиле.
    Get-Process yadclient-gui -ErrorAction SilentlyContinue | Where-Object Path -eq $expectedGui | ForEach-Object {
        $_.Kill(); $_.WaitForExit()
    }
}
