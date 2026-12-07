$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$output = Join-Path $root 'target/installer'
$triple = 'x86_64-pc-windows-msvc'
$previousSdk = $env:WINFSP_SDK
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS

Push-Location $root
try {
    $winfsp = & "$PSScriptRoot/winfsp.ps1" -Root $root
    $env:WINFSP_SDK = $winfsp.Sdk
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Could not read the Cargo package version.' }
    $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -eq 'yadclient'
    $version = $package.version
    if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Unsupported MSI version: $version" }

    # Включаем библиотеку времени выполнения MSVC в исполняемые файлы поставки.
    $env:CARGO_ENCODED_RUSTFLAGS = '-Ctarget-feature=+crt-static'
    cargo build --locked --release --lib --bins --target $triple --target-dir $output
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the Windows executables.' }

    dotnet tool restore
    if ($LASTEXITCODE -ne 0) { throw 'Could not restore WiX.' }
    foreach ($line in Get-Content -LiteralPath "$PSScriptRoot/extensions.rsp") {
        $extension = $line -replace '^-ext\s+', ''
        dotnet wix extension add -g $extension
        if ($LASTEXITCODE -ne 0) { throw "Could not restore $extension." }
    }
    $binaries = Join-Path $output "$triple/release"
    Copy-Item -LiteralPath $winfsp.Msi -Destination (Join-Path $binaries 'WinFsp.msi') -Force
    dotnet wix extension add -g WixToolset.BootstrapperApplications.wixext/5.0.2
    if ($LASTEXITCODE -ne 0) { throw 'Could not restore WiX Burn.' }
    $msi = Join-Path $output "YadClient-$version-x64.msi"
    & "$PSScriptRoot/package.ps1" -Version $version -Culture ru-RU -Binaries $binaries -OutputFile $msi
    $english = Join-Path $output "YadClient-$version-x64-en-US.msi"
    & "$PSScriptRoot/package.ps1" -Version $version -Culture en-US -Binaries $binaries -OutputFile $english
    $stageDirectory = Join-Path $output 'driver-stage'
    $null = New-Item -ItemType Directory -Force -Path $stageDirectory
    $driverStage = Join-Path $stageDirectory "YadClient-DriverStage-$version-x64.msi"
    $stageResponse = Join-Path $stageDirectory 'build.rsp'
    @(
        "-d ProductVersion=$version"
        "-d `"DriverBootExe=$binaries/driver-boot.exe`""
        "-d `"WinFspMsi=$($winfsp.Msi)`""
    ) | Set-Content -LiteralPath $stageResponse -Encoding utf8
    dotnet wix build -arch x64 "@$stageResponse" -intermediateFolder "$stageDirectory/wix" -pdbtype none -o $driverStage installer/DriverStage.wxs
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the WinFsp startup task package.' }
    foreach ($packagePath in $english, $msi) {
        $setup = [IO.Path]::ChangeExtension($packagePath, '.exe')
        $culture = if ($packagePath -eq $msi) { "ru-RU" } else { "en-US" }
        $response = Join-Path $output 'bundle-build.rsp'
        @(
            '-ext WixToolset.BootstrapperApplications.wixext/5.0.2'
            '-ext WixToolset.Util.wixext/5.0.2'
            "-d BundleCulture=$culture"
            "-d ProductVersion=$version"
            "-d `"ClientMsi=$packagePath`""
            "-d `"WinFspMsi=$($winfsp.Msi)`""
            "-d `"DriverStageMsi=$driverStage`""
            "-d `"PreflightExe=$(Join-Path $binaries 'installer-preflight.exe')`""
        ) | Set-Content -LiteralPath $response -Encoding utf8
        dotnet wix build -arch x64 "@$response" -intermediateFolder "$output/bundle/$([IO.Path]::GetFileNameWithoutExtension($setup))" -pdbtype none -o $setup installer/Bundle.wxs
        if ($LASTEXITCODE -ne 0) { throw 'Could not build the offline setup.' }
        Write-Output $setup
    }
} finally {
    $env:WINFSP_SDK = $previousSdk
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    Pop-Location
}
