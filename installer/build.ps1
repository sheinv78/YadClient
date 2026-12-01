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

    # Включаем библиотеку времени выполнения MSVC в оба файла поставки.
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
    $themeDir = Join-Path $output 'bundle/localized-theme'
    $theme = Join-Path $themeDir 'thm.xml'
    foreach ($packagePath in $english, $msi) {
        $setup = [IO.Path]::ChangeExtension($packagePath, '.exe')
        $culture = if ($packagePath -eq $msi) { "ru-RU" } else { "en-US" }
        if ($culture -eq 'ru-RU') {
            # При 96 DPI WiX 5 может оставить исходную ширину из темы. Вносим
            # размеры из перевода непосредственно в тему той же версии WiX.
            $englishSetup = [IO.Path]::ChangeExtension($english, '.exe')
            dotnet wix burn extract $englishSetup -oba $themeDir -o "$themeDir/packages"
            if ($LASTEXITCODE -ne 0) { throw 'Could not extract the standard installer theme.' }
            $layout = [xml](Get-Content -Raw -LiteralPath $theme)
            $russian = [xml](Get-Content -Raw -LiteralPath "$PSScriptRoot/bundle.ru-RU.wxl")
            foreach ($override in $russian.WixLocalization.UI) {
                $buttons = @($layout.Theme.Window.Page.Button | Where-Object Name -eq $override.Control)
                if ($buttons.Count -ne 1) { throw "Missing or ambiguous theme button: $($override.Control)" }
                $buttons[0].SetAttribute('Width', $override.Width)
            }
            $layout.Save($theme)
        }
        $response = Join-Path $output 'bundle-build.rsp'
        @(
            '-ext WixToolset.BootstrapperApplications.wixext/5.0.2'
            '-ext WixToolset.Util.wixext/5.0.2'
            "-d BundleCulture=$culture"
            "-d `"BundleTheme=$theme`""
            "-d ProductVersion=$version"
            "-d `"ClientMsi=$packagePath`""
            "-d `"WinFspMsi=$($winfsp.Msi)`""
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
