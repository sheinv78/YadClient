$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$scratch = Join-Path $root 'target/installer/driver-selection'
$null = New-Item -ItemType Directory -Force -Path $scratch
[xml]$doc = Get-Content -LiteralPath "$PSScriptRoot/Bundle.wxs" -Raw
$bundle = $doc.DocumentElement.Bundle
$bundle.SetAttribute('Name', 'YadClient driver selection test')
$bundle.SetAttribute('UpgradeCode', [guid]::NewGuid().ToString())

# Use Burn's own condition evaluator with the same package conditions as setup.
# Only this test bundle accepts simulated registry, product and file search results.
$driverPath = Join-Path ([Environment]::SystemDirectory) 'disko\winfsp_x64.sys'
$inputs = @{
    InstalledWinFspVersion = @('version', '0.0.0.0')
    WinFspImage = @('string', ('\??\' + $driverPath))
    WinFspStart = @('numeric', '3')
    WinFspSxs = @('numeric', '0')
    DiskODriverVersion = @('version', '1.6.20027.0')
}
foreach ($key in $inputs.Keys) {
    $search = $bundle.SelectSingleNode("*[@Variable='$key']")
    $variable = $doc.CreateElement('Variable', $bundle.NamespaceURI)
    $variable.SetAttribute('Name', $key)
    $variable.SetAttribute('Type', $inputs[$key][0])
    $variable.SetAttribute('Value', $inputs[$key][1])
    $null = $variable.SetAttribute('Overridable', $doc.DocumentElement.GetNamespaceOfPrefix('bal'), 'yes')
    $null = $bundle.ReplaceChild($variable, $search)
}
$bundle.SelectSingleNode("*[@Id='ResetDiskO']").RemoveAttribute('After')

# Exercise real install plans, replacing MSI/EXE actions with Windows help commands.
$chain = $doc.CreateElement('Chain', $bundle.NamespaceURI)
$commands = @{ WinFspPreflight = 'whoami.exe'; WinFsp = 'where.exe'; Client = 'cmd.exe'; DriverStage = 'attrib.exe'; DriverRestart = 'sort.exe' }
foreach ($node in $bundle.Chain.SelectNodes('*')) {
    if ($node.LocalName -eq 'RollbackBoundary') {
        $null = $chain.AppendChild($node.CloneNode($true))
        continue
    }
    $id = $node.GetAttribute('Id')
    $package = $doc.CreateElement('ExePackage', $bundle.NamespaceURI)
    $attributes = @{
        Id = $id; SourceFile = (Join-Path ([Environment]::SystemDirectory) $commands[$id])
        DetectCondition = '0'; InstallArguments = '/?'
        Permanent = 'yes'; PerMachine = 'no'; Cache = 'remove'
    }
    if ($node.HasAttribute('InstallCondition')) { $attributes.InstallCondition = $node.GetAttribute('InstallCondition') }
    if ($id -eq 'Client') { $attributes.InstallArguments = '/d /c exit 0' }
    foreach ($attribute in $attributes.Keys) { $package.SetAttribute($attribute, $attributes[$attribute]) }
    $null = $chain.AppendChild($package)
}
$null = $bundle.ReplaceChild($chain, $bundle.Chain)
$doc.Save("$scratch/scenarios.wxs")

function Test-Plan([string]$Name, [string]$Mode, [string[]]$Overrides = @()) {
    $log = Join-Path $scratch "$Name.log"
    $arguments = @('/quiet', '/norestart', '/log', ('"{0}"' -f $log)) + $Overrides
    $process = Start-Process "$scratch/scenarios.exe" -ArgumentList $arguments -WindowStyle Hidden -PassThru -Wait
    if ($process.ExitCode) { throw "$Name failed with $($process.ExitCode). See $log." }
    $lines = Get-Content -LiteralPath $log
    foreach ($id in $commands.Keys) {
        $install = $id -eq 'Client' -or ($Mode -eq 'Direct' -and $id -in 'WinFspPreflight','WinFsp') -or
            ($Mode -eq 'Staged' -and $id -in 'DriverStage','DriverRestart')
        $Expected = if ($install) { 'Install' } else { 'None' }
        if (!(Select-String -LiteralPath $log -Pattern "Planned package: $id, .*?execute: $Expected,")) {
            throw "$Name expected $Expected for $id. See $log."
        }
    }
    if ($Mode -eq 'Staged') {
        $applied = @(foreach ($line in $lines) {
            if ($line -match 'Applied execute package: (\w+), result: 0x0') { $Matches[1] }
        })
        if (($applied -join ',') -ne 'Client,DriverStage,DriverRestart') { throw "Incorrect migration sequence in $log." }
    }
}

Push-Location $root
try {
    dotnet wix build -arch x64 '@target/installer/bundle-build.rsp' -intermediateFolder "$scratch/build" -pdbtype none -o "$scratch/scenarios.exe" "$scratch/scenarios.wxs"
    if ($LASTEXITCODE) { throw 'Could not build the driver selection test bundle.' }
    Test-Plan 'compatible-disko' None
    Test-Plan 'explicitly-keep-disko' None @('InstallWinFsp2=0')
    Test-Plan 'compatible-dos-path' None @(('"WinFspImage={0}"' -f $driverPath))
    Test-Plan 'requested-upgrade' Staged @('InstallWinFsp2=1')
    Test-Plan 'requested-on-repair' Staged @('/repair', 'InstallWinFsp2=1')
    Test-Plan 'unknown-service' Direct @('WinFspImage=unrelated.sys')
    Test-Plan 'unknown-file-version' Direct @('DiskODriverVersion=1.5.0.0')
    Test-Plan 'disabled-service' Direct @('WinFspStart=4')
    Test-Plan 'has-sxs-runtime' Direct @('WinFspSxs=1')
    Test-Plan 'already-installed' None @('InstalledWinFspVersion=2.2.26323', 'InstallWinFsp2=1')
} finally { Pop-Location }
