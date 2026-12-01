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
    $binaries = Join-Path $output "$triple/release"
    $msi = Join-Path $output "YadClient-$version-x64.msi"
    dotnet wix build -arch x64 -d "ProductVersion=$version" -b "Binaries=$binaries" `
        -intermediateFolder (Join-Path $output 'wix') -pdbtype none -o $msi installer/Package.wxs
    if ($LASTEXITCODE -ne 0) { throw 'Could not build the MSI.' }
    Write-Output $msi
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS = $previousFlags
    Pop-Location
}
