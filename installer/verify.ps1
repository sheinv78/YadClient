param([Parameter(Mandatory)][string]$Msi)

$ErrorActionPreference = 'Stop'
$package = (Resolve-Path -LiteralPath $Msi).Path
$name = [IO.Path]::GetFileName($package)
if ($name -notmatch '^YadClient-(\d+\.\d+\.\d+)-x64\.msi$') { throw "Unexpected package: $name" }
$version = $Matches[1]
$englishPackage = Join-Path (Split-Path -Parent $package) "YadClient-$version-x64-en-US.msi"
$root = Split-Path -Parent $PSScriptRoot
$output = Split-Path -Parent $package
$binaries = Join-Path $output 'x86_64-pc-windows-msvc/release'
$scratch = Join-Path $output ('smoke/' + [guid]::NewGuid().ToString('N'))
$local = [Environment]::GetFolderPath('LocalApplicationData')
$data = Join-Path $local 'YadClient'
$installed = Join-Path $local 'Programs/YadClient'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'YadClient.lnk'
$upgradeCode = '{B46BBDA0-C4D4-4261-8DE2-AEA03166750E}'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$guiCommand = '"' + (Join-Path $installed 'yadclient-gui.exe') + '" --startup'

Add-Type -Namespace YadClientTest -Name Installer -MemberDefinition @'
[DllImport("msi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
public static extern uint MsiEnumRelatedProductsW(string upgradeCode, uint reserved, uint index,
    System.Text.StringBuilder productCode);
[DllImport("msi.dll", CharSet = CharSet.Unicode, ExactSpelling = true)]
public static extern uint MsiGetProductInfoExW(string productCode, string userSid, uint context,
    string property, System.Text.StringBuilder value, ref uint length);
'@

function Get-Registration {
    for ($index = 0; ; $index++) {
        $code = [Text.StringBuilder]::new(39)
        $result = [YadClientTest.Installer]::MsiEnumRelatedProductsW($upgradeCode, 0, $index, $code)
        if ($result -eq 259) { break }
        if ($result -ne 0) { throw "Cannot enumerate installed products: $result" }
        $value = [Text.StringBuilder]::new(32)
        [uint32]$length = $value.Capacity
        # Контекст USERUNMANAGED проверяет установку именно для текущего пользователя.
        $result = [YadClientTest.Installer]::MsiGetProductInfoExW(
            $code.ToString(), [NullString]::Value, 2, 'VersionString', $value, [ref]$length)
        if ($result -ne 0) { throw "Cannot read the per-user installation for $code (error $result)." }
        [pscustomobject]@{ProductCode=$code.ToString(); DisplayVersion=$value.ToString()}
    }
}

function Assert-Version([string]$Expected) {
    $entries = @(Get-Registration)
    if ($entries.Count -ne 1 -or $entries[0].DisplayVersion -ne $Expected) {
        throw "Expected one installed copy of YadClient $Expected. Found $($entries.Count): $($entries.DisplayVersion -join ', ')."
    }
}

function Invoke-Installer([string]$Action, [string]$Source, [string]$Step, [int[]]$Expected = @(0)) {
    $log = Join-Path $scratch "$Step.log"
    $arguments = "/$Action `"$Source`" /qn /norestart /l*v `"$log`""
    $run = Start-Process msiexec.exe -ArgumentList $arguments -WindowStyle Hidden -PassThru
    if (!$run.WaitForExit(180000)) { throw "$Step timed out. Log: $log" }
    if ($run.ExitCode -notin $Expected) {
        Get-Content -LiteralPath $log | Select-String 'Return value 3' -Context 8,1 | Out-Host
        throw "$Step failed with exit code $($run.ExitCode). Log: $log"
    }
    Write-Host "$Step completed with exit code $($run.ExitCode)."
}

function Assert-SameFile([string]$Source, [string]$Copy) {
    if ((Get-FileHash -LiteralPath $Source).Hash -ne (Get-FileHash -LiteralPath $Copy).Hash) {
        throw "Installed file differs from its source: $Copy"
    }
}

function Wait-ForDesktop([int]$PreviousId = 0) {
    $expected = Join-Path $installed 'yadclient-gui.exe'
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    do {
        $apps = @(Get-Process yadclient-gui -ErrorAction SilentlyContinue | Where-Object Path -eq $expected)
        if ($apps.Count -eq 1 -and $apps[0].Id -ne $PreviousId -and $apps[0].WaitForInputIdle(5000)) { return $apps[0] }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $deadline)
    throw 'The installed desktop client did not start or was not replaced.'
}

# Проверка создаёт профиль с настройками и проходит настоящий цикл установки Windows Installer.
if ((Test-Path -LiteralPath $data) -or (Test-Path -LiteralPath $installed) -or
    (Test-Path -LiteralPath $shortcut) -or @(Get-Registration).Count -or
    (Get-ItemProperty -LiteralPath $runKey -ErrorAction SilentlyContinue).YadClient) {
    throw 'Run this test in a clean Windows profile without YadClient.'
}
$null = New-Item -ItemType Directory -Path $scratch -Force
$folder = (New-Item -ItemType Directory -Path (Join-Path $scratch 'My Disk')).FullName
$null = New-Item -ItemType Directory -Path $data
$settings = Join-Path $data 'desktop.json'
$sentinel = Join-Path $folder 'local-file.txt'
$config = @{folder=$folder; resume=$false} | ConvertTo-Json
[IO.File]::WriteAllText($settings, $config)
[IO.File]::WriteAllText($sentinel, 'local data')
$previous = Join-Path $output 'verified-previous.msi'

Push-Location $root
try {
    foreach ($localized in $package, $englishPackage) {
        dotnet wix msi validate $localized
        if ($LASTEXITCODE -ne 0) { throw "MSI validation failed for $localized." }
    }
    & "$PSScriptRoot/package.ps1" -Version 0.0.1 -Culture en-US -Binaries $binaries -OutputFile $previous

    Invoke-Installer i $previous install
    Assert-Version '0.0.1'
    if (Get-Process yadclient-gui -ErrorAction SilentlyContinue) { throw 'Quiet setup started the desktop client.' }
    if (!(Test-Path -LiteralPath $runKey)) { $null = New-Item -Path $runKey }
    Set-ItemProperty -LiteralPath $runKey -Name YadClient -Value $guiCommand
    Start-Process (Join-Path $installed 'yadclient-gui.exe') -ArgumentList '--startup' -WindowStyle Hidden
    $original = Wait-ForDesktop
    Invoke-Installer i $package upgrade
    Assert-Version $version
    $restored = Wait-ForDesktop $original.Id
    if ((Get-ItemPropertyValue -LiteralPath $runKey -Name YadClient) -cne $guiCommand) {
        throw 'Upgrade changed the startup command.'
    }
    Invoke-Installer i $previous downgrade @(1603, 1638)
    Assert-Version $version

    $cli = Join-Path $installed 'yadclient.exe'
    $gui = Join-Path $installed 'yadclient-gui.exe'
    Remove-Item -LiteralPath $cli
    Invoke-Installer fa $package repairRunning
    $repaired = Wait-ForDesktop $restored.Id
    & $cli installer-stop
    if ($LASTEXITCODE -ne 0 -or !$repaired.WaitForExit(10000)) { throw 'Could not stop the repaired client.' }
    Assert-SameFile (Join-Path $binaries 'yadclient.exe') $cli
    Assert-SameFile (Join-Path $binaries 'yadclient-gui.exe') $gui
    Assert-SameFile (Join-Path $binaries 'WinFsp.msi') (Join-Path $installed 'WinFsp.msi')
    Assert-SameFile (Join-Path $root 'LICENSE') (Join-Path $installed 'LICENSE.txt')
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
    if (!(Test-Path -LiteralPath $shortcut) -or $link.TargetPath -ne $gui) { throw 'Invalid Start menu shortcut.' }
    $help = & $cli --help
    if ($LASTEXITCODE -ne 0 -or !($help -match 'yadclient status')) { throw 'Installed CLI did not start.' }

    $start = [Diagnostics.ProcessStartInfo]::new($link.TargetPath)
    $start.UseShellExecute = $false
    $start.EnvironmentVariables['YADISK_TOKEN'] = ' '
    $app = [Diagnostics.Process]::Start($start)
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        do {
            $app.Refresh()
            if ($app.HasExited -or $app.MainWindowTitle -like 'YadClient — *') { break }
            Start-Sleep -Milliseconds 100
        } while ([DateTime]::UtcNow -lt $deadline)
        if ($app.HasExited -or $app.MainWindowTitle -notlike 'YadClient — *' -or !$app.WaitForInputIdle(5000)) {
            throw 'The installed desktop client did not open its window.'
        }
    } finally {
        if (!$app.HasExited) { $app.Kill(); $app.WaitForExit() }
        $app.Dispose()
    }

    Remove-Item -LiteralPath $cli
    Invoke-Installer fa $package repair
    if (Get-Process yadclient-gui -ErrorAction SilentlyContinue) { throw 'Repair unexpectedly launched the desktop client.' }
    Assert-SameFile (Join-Path $binaries 'yadclient.exe') $cli
    Invoke-Installer x $package uninstall
    if ((Get-ItemProperty -LiteralPath $runKey -ErrorAction SilentlyContinue).YadClient) {
        throw 'The installed startup command remains after uninstall.'
    }
    if ((Test-Path -LiteralPath $installed) -or (Test-Path -LiteralPath $shortcut) -or
        (Test-Path -LiteralPath 'HKCU:\Software\YadClient\Installer') -or @(Get-Registration).Count) {
        throw 'Package files or registration remain after uninstall.'
    }
    if ([IO.File]::ReadAllText($sentinel) -cne 'local data' -or [IO.File]::ReadAllText($settings) -cne $config) {
        throw 'Uninstall changed the sync folder or the user settings.'
    }
    & "$PSScriptRoot/verify-ui.ps1" -Package $englishPackage -Log (Join-Path $scratch 'interactive-en.log') -Launch $false
    Assert-Version $version
    Invoke-Installer x $englishPackage removeEnglish
    & "$PSScriptRoot/verify-ui.ps1" -Package $package -Log (Join-Path $scratch 'interactive-ru.log') -Launch $true
    Assert-Version $version
    $portable = '"' + (Join-Path $scratch 'portable/yadclient-gui.exe') + '" --startup'
    Set-ItemProperty -LiteralPath $runKey -Name YadClient -Value $portable
    Invoke-Installer x $package removeWithPortableStartup
    if ((Get-ItemPropertyValue -LiteralPath $runKey -Name YadClient) -cne $portable) {
        throw 'Uninstall changed the startup command of another installation.'
    }
} finally {
    Pop-Location
    foreach ($entry in @(Get-Registration)) { Invoke-Installer x $entry.ProductCode cleanup }
    if ((Get-ItemProperty -LiteralPath $runKey -ErrorAction SilentlyContinue).YadClient) {
        Remove-ItemProperty -LiteralPath $runKey -Name YadClient
    }
    if (Test-Path -LiteralPath $settings) { Remove-Item -LiteralPath $settings }
    if ((Test-Path -LiteralPath $data) -and !(Get-ChildItem -LiteralPath $data -Force)) {
        [IO.Directory]::Delete($data)
    }
}
