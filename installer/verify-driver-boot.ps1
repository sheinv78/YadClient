$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:YADCLIENT_TEST_RUNNER -ne 'github-hosted' -or
    !$IsWindows -or ![Environment]::Is64BitProcess) {
    throw 'This driver installation test requires a disposable GitHub-hosted Windows x64 runner.'
}

$root = Split-Path -Parent $PSScriptRoot
$output = Join-Path $root 'target/installer'
$packages = @(Get-ChildItem "$output/driver-stage" -Filter 'YadClient-DriverStage-*-x64.msi' -File)
if ($packages.Count -ne 1) { throw 'Expected exactly one driver staging MSI.' }
$stage = $packages[0].FullName
$directory = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'YadClient Driver Setup'
$taskName = 'YadClient WinFsp Setup {8704CE67-C889-4361-BE55-0D27CAECAB36}'
$vendor = '{6C5B526B-1884-4388-B46B-5349A211BDD4}'
$installer = New-Object -ComObject WindowsInstaller.Installer
$logs = Join-Path $output 'driver-boot-smoke'
$null = New-Item -ItemType Directory -Force -Path $logs
$fixtureDir = Join-Path $output 'driver-boot-fixture'
$fixture = Join-Path $fixtureDir 'migration.exe'

function Get-ProductCode([string]$Msi) {
    $db = $installer.OpenDatabase($Msi, 0)
    $view = $db.OpenView("SELECT Value FROM Property WHERE Property='ProductCode'")
    $null = $view.Execute()
    $view.Fetch().StringData(1)
}
function New-MigrationFixture {
    $null = New-Item -ItemType Directory -Force -Path $fixtureDir
    [xml]$doc = Get-Content -LiteralPath "$PSScriptRoot/Bundle.wxs" -Raw
    $bundle = $doc.DocumentElement.Bundle
    $bundle.SetAttribute('Name', 'YadClient boot migration integration test')
    $bundle.SetAttribute('UpgradeCode', [guid]::NewGuid().ToString())
    # The runner has no Disk-O installation. Replace only this hardware result;
    # preserve the actual client, MSI, privileged worker, restart and resume.
    $bundle.SelectSingleNode("*[@Id='UseDiskO']").SetAttribute('Condition', '1')
    $doc.Save("$fixtureDir/Bundle.wxs")
    dotnet wix build -arch x64 '@target/installer/bundle-build.rsp' -intermediateFolder "$fixtureDir/wix" -pdbtype none -o $fixture "$fixtureDir/Bundle.wxs"
    if ($LASTEXITCODE) { throw 'Could not build the migration integration fixture.' }
}
function Invoke-Bundle([string]$Action, [string]$Step, [int[]]$Expected, [string]$Override) {
    $argsLine = '/{0} /quiet /norestart /log "{1}" {2}' -f $Action, (Join-Path $logs "$Step.log"), $Override
    $process = Start-Process $fixture -ArgumentList $argsLine -WindowStyle Hidden -PassThru -Wait
    if ($process.ExitCode -notin $Expected) { throw "$Step returned $($process.ExitCode). See $logs." }
}

function Get-BootTask {
    Get-ScheduledTask -TaskPath '\' -TaskName $taskName -ErrorAction SilentlyContinue
}
function Invoke-Msi([string]$Action, [string]$Package, [string]$Step) {
    $argsLine = '/{0} "{1}" /qn /norestart /l*v "{2}"' -f $Action, $Package, (Join-Path $logs "$Step.log")
    $process = Start-Process msiexec.exe -ArgumentList $argsLine -WindowStyle Hidden -PassThru -Wait
    if ($process.ExitCode -notin 0,3010) { throw "$Step returned $($process.ExitCode). See $logs." }
}
function Assert-Armed {
    $task = Get-BootTask
    if (!$task -or $task.Principal.UserId -notin 'SYSTEM','S-1-5-18','NT AUTHORITY\SYSTEM' -or
        $task.Triggers.Count -ne 1 -or $task.Triggers[0].CimClass.CimClassName -ne 'MSFT_TaskBootTrigger' -or
        $task.Actions.Count -ne 1 -or $task.Actions[0].Execute.Trim('"') -ne (Join-Path $directory 'driver-boot.exe') -or
        $task.Actions[0].Arguments -ne '--install' -or !(Test-Path -LiteralPath "$directory/armed") -or
        !(Test-Path -LiteralPath "$directory/pending")) { throw 'Expected an armed SYSTEM boot task for the protected helper.' }
}
function Assert-StageRemoved {
    if ((Get-BootTask) -or (Test-Path -LiteralPath $directory)) { throw 'Driver staging files or scheduled task remain.' }
}

Assert-StageRemoved
$clientPackages = @(Get-ChildItem $output -Filter 'YadClient-*-x64.msi' -File)
if ($clientPackages.Count -ne 1) { throw 'Expected exactly one Russian client MSI.' }
$client = Get-ProductCode $clientPackages[0].FullName
$stageCode = Get-ProductCode $stage
if ($installer.ProductState($client) -ne -1 -or $installer.ProductState($stageCode) -ne -1) {
    throw 'The migration test requires a clean YadClient installation state.'
}
if ($installer.ProductState($vendor) -ne -1 -or (Get-ChildItem 'HKLM:/SYSTEM/CurrentControlSet/Services/WinFsp*')) {
    throw 'Driver setup must be tested on a runner without WinFsp.'
}

$previousSdk = $env:WINFSP_SDK
$stageInstalled = $false
$bundleStarted = $false
Push-Location $root
try {
    Invoke-Msi i $stage 'stage-cancelled'
    $stageInstalled = $true
    Assert-Armed
    Invoke-Msi fa $stage 'repair'
    Assert-Armed
    Invoke-Msi x $stage 'cancel-before-boot'
    $stageInstalled = $false
    Assert-StageRemoved
    if ($installer.ProductState($vendor) -ne -1) { throw 'Staging installed the driver before the boot task ran.' }

    New-MigrationFixture
    $bundleStarted = $true
    Invoke-Bundle install 'before-boot' @(0,1641,3010) 'InstallWinFsp2=1'
    $first = Get-Content -LiteralPath "$logs/before-boot.log"
    if (!($first -match 'resume: Reboot Pending') -or !($first -match 'Variable: WixBundleForcedRestartPackage = DriverRestart') -or
        ($first -match 'Applying execute package: (WinFsp|WinFspPreflight),') -or $installer.ProductState($client) -ne 5 -or
        $installer.ProductState($stageCode) -ne 5 -or $installer.ProductState($vendor) -ne -1) {
        throw 'Expected the client and stage installed, the vendor MSI deferred, and the bundle ready to resume.'
    }
    Assert-Armed
    # Run the actual registered task through the scheduler as LocalSystem. A hosted
    # runner cannot reboot and return to the same workflow step.
    Start-ScheduledTask -TaskPath '\' -TaskName $taskName
    $deadline = [DateTime]::UtcNow.AddMinutes(4)
    do {
        Start-Sleep -Seconds 1
        $done = (Test-Path -LiteralPath "$directory/result.txt") -and !(Get-BootTask)
    } while (!$done -and [DateTime]::UtcNow -lt $deadline)
    if (!$done) { throw 'The worker did not report a result and remove its task.' }
    $result = (Get-Content -LiteralPath "$directory/result.txt" -Raw).Trim()
    if ($result -notin '0','3010','1641' -or (Test-Path "$directory/pending") -or (Test-Path "$directory/armed") -or
        !(Test-Path -LiteralPath "$directory/winfsp-install.log") -or $installer.ProductState($vendor) -ne 5 -or
        $installer.ProductInfo($vendor, 'VersionString') -ne '2.2.26323') {
        throw "The one-shot task did not install the expected WinFsp product (result $result)."
    }

    Invoke-Bundle install 'after-boot' @(0,3010)
    $second = Get-Content -LiteralPath "$logs/after-boot.log"
    $checks = @(Get-ChildItem $logs -Filter '*_DriverRestart.log' -File | Get-Content)
    if (!($second -match 'Variable: DriverResumePackage = DriverRestart') -or
        !($second -match 'Applied execute package: DriverRestart, result: 0x0') -or
        ($second -match 'resume: Reboot Pending|Applying execute package: (WinFsp|WinFspPreflight),') -or
        !($checks -match 'WinFsp boot task in .*resumed=true') -or !($checks -match 'Boot MSI result \d+; registered=true') -or
        $installer.ProductState($client) -ne 5 -or (Get-BootTask)) {
        throw 'The resumed bundle did not confirm the real driver installation and complete the saved plan.'
    }

    $env:WINFSP_SDK = (Resolve-Path 'target/winfsp-sdk/DYNAMIC').Path
    cargo test --locked --lib winfsp_volume_reads_writes_and_recovers_unconfirmed_uploads -- --ignored --nocapture
    if ($LASTEXITCODE) { throw 'Could not mount, write and reconnect a drive using the boot-installed WinFsp.' }
} finally {
    $env:WINFSP_SDK = $previousSdk
    Pop-Location
    foreach ($file in 'winfsp-install.log','result.txt') {
        if (Test-Path -LiteralPath "$directory/$file") { Copy-Item -LiteralPath "$directory/$file" -Destination $logs -Force }
    }
    try {
        if ($bundleStarted) { Invoke-Bundle uninstall 'remove-bundle' @(0,3010) }
        if ($stageInstalled) { Invoke-Msi x $stage 'remove-stage' }
    } finally {
        if ($installer.ProductState($vendor) -eq 5) { Invoke-Msi x $vendor 'remove-driver' }
    }
}
Assert-StageRemoved
if ($installer.ProductState($client) -ne -1 -or $installer.ProductState($stageCode) -ne -1) {
    throw 'The fixture left a registered client or staging MSI.'
}
if ($installer.ProductState($vendor) -ne -1) { throw 'WinFsp remains registered before the fresh bundle test.' }
