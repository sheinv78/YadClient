$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$output = Join-Path $root 'target/installer'
$triple = 'x86_64-pc-windows-msvc'
$previousFlags = $env:CARGO_ENCODED_RUSTFLAGS

Push-Location $root
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { throw 'Could not read the Cargo package version.' }
    $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -eq 'yadclient'
    $version = $package.version
    if ($version -notmatch '^\d+\.\d+\.\d+$') { throw "Unsupported MSI version: $version" }

    # Включаем библиотеку времени выполнения MSVC в оба файла поставки.
    $env:CARGO_ENCODED_RUSTFLAGS = '-Ctarget-feature=+crt-static'
    cargo build --locked --release --bins --target $triple --target-dir $output
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the Windows executables.' }

    dotnet tool restore
    if ($LASTEXITCODE -ne 0) { throw 'Could not restore WiX.' }
    dotnet wix extension add -g WixToolset.UI.wixext/5.0.2
    if ($LASTEXITCODE -ne 0) { throw 'Could not restore the WiX dialog library.' }
    $binaries = Join-Path $output "$triple/release"
    $msi = Join-Path $output "YadClient-$version-x64.msi"
    & "$PSScriptRoot/package.ps1" -Version $version -Culture ru-RU -Binaries $binaries -OutputFile $msi
    $english = Join-Path $output "YadClient-$version-x64-en-US.msi"
    & "$PSScriptRoot/package.ps1" -Version $version -Culture en-US -Binaries $binaries -OutputFile $english
    Write-Output $msi, $english
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    Pop-Location
}
