param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$Log,
    [Parameter(Mandatory)][bool]$Launch
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$expectedGui = [IO.Path]::Combine([Environment]::GetFolderPath('LocalApplicationData'), 'Programs', 'YadClient', 'yadclient-gui.exe')
if ((Test-Path -LiteralPath $expectedGui) -or (Get-Process yadclient-gui -ErrorAction SilentlyContinue)) {
    throw 'Interactive setup must be tested in a clean Windows profile.'
}
$interactive = Start-Process msiexec.exe -ArgumentList "/i `"$Package`" /norestart /l*v `"$Log`"" -PassThru
$desktop = [Windows.Automation.AutomationElement]::RootElement
$children = [Windows.Automation.TreeScope]::Children
$all = [Windows.Automation.TreeScope]::Descendants
$processFilter = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::ProcessIdProperty, $interactive.Id)
$enabled = [Windows.Automation.PropertyCondition]::new(
    [Windows.Automation.AutomationElement]::IsEnabledProperty, $true)

function Find-Control([string]$Type, [string]$Pattern) {
    $deadline = [DateTime]::UtcNow.AddSeconds(55)
    do {
        foreach ($window in $desktop.FindAll($children, $processFilter)) {
            foreach ($control in $window.FindAll($all, $enabled)) {
                if ($control.Current.ControlType.ProgrammaticName -eq "ControlType.$Type" -and
                    !$control.Current.IsOffscreen -and $control.Current.Name.Replace('&','') -match $Pattern) {
                    return $control
                }
            }
        }
        if ($interactive.HasExited) { throw "The installer exited before $Pattern appeared." }
        Start-Sleep -Milliseconds 150
    } while ([DateTime]::UtcNow -lt $deadline)
    throw "Installer control was not found: $Type $Pattern"
}

function Press-Button([string]$Pattern) {
    $button = Find-Control Button $Pattern
    $button.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}

try {
    $license = Find-Control CheckBox '.+'
    $license.GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Toggle()
    Press-Button '^(Install|Установить)$'
    $label = if ($Package -like '*-en-US.msi') { '^Launch YadClient$' } else { '^Запустить YadClient$' }
    $choice = (Find-Control CheckBox $label).GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern)
    if ($choice.Current.ToggleState -ne 'On') { throw 'Launching the desktop client must be checked by default.' }
    if (!$Launch) { $choice.Toggle() }
    Press-Button '^(Finish|Готово|Завершить)$'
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
