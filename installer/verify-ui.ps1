param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$Log,
    [Parameter(Mandatory)][bool]$Launch
)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace YadClientTest -Name SetupWindow -MemberDefinition @'
public delegate bool EnumWindow(IntPtr window, IntPtr context);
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
public static Button[] Buttons(int process) {
    var found = new System.Collections.Generic.List<Button>();
    var text = new System.Text.StringBuilder(512);
    EnumWindows((root, _) => {
        int pid; GetWindowThreadProcessId(root, out pid);
        GetWindowText(root, text, text.Capacity);
        if (pid != process && (text.ToString().IndexOf("YadClient", StringComparison.OrdinalIgnoreCase) < 0 ||
            !System.Diagnostics.Process.GetProcessById(pid).ProcessName.Equals("msiexec", StringComparison.OrdinalIgnoreCase))) return true;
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
'@
$expectedGui = [IO.Path]::Combine([Environment]::GetFolderPath('LocalApplicationData'), 'Programs', 'YadClient', 'yadclient-gui.exe')
if ((Test-Path -LiteralPath $expectedGui) -or (Get-Process yadclient-gui -ErrorAction SilentlyContinue)) {
    throw 'Interactive setup must be tested in a clean Windows profile.'
}
$start = [Diagnostics.ProcessStartInfo]::new('msiexec.exe')
$start.UseShellExecute = $false
foreach ($argument in '/i', $Package, '/norestart', '/l*v', $Log) { $start.ArgumentList.Add($argument) }
$interactive = [Diagnostics.Process]::Start($start)
function Find-Control([string]$Type, [string]$Pattern) {
    $deadline = [DateTime]::UtcNow.AddSeconds(55)
    do {
        $buttons = [YadClientTest.SetupWindow]::Buttons($interactive.Id)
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

try {
    $license = Find-Control CheckBox '.+'
    Press-Control $license
    Press-Control (Find-Control Button '^(Install|Установить)$')
    $label = if ($Package -like '*-en-US.msi') { '^Launch YadClient$' } else { '^Запустить YadClient$' }
    $choice = Find-Control CheckBox $label
    if ([YadClientTest.SetupWindow]::SendMessage($choice, 0xF0, [IntPtr]::Zero, [IntPtr]::Zero).ToInt32() -ne 1) {
        throw 'Launching the desktop client must be checked by default.'
    }
    if (!$Launch) { Press-Control $choice }
    Press-Control (Find-Control Button '^(Finish|Готово|Завершить)$')
    if (!$interactive.WaitForExit(30000) -or $interactive.ExitCode -ne 0) { throw 'Interactive setup did not finish.' }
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
} finally {
    if (!$interactive.HasExited) { $interactive.Kill(); $interactive.WaitForExit() }
    $interactive.Dispose()
    # Сценарий вызывается только из проверки в чистом профиле.
    Get-Process yadclient-gui -ErrorAction SilentlyContinue | Where-Object Path -eq $expectedGui | ForEach-Object {
        $_.Kill(); $_.WaitForExit()
    }
}
