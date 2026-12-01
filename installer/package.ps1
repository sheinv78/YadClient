param(
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][ValidateSet('ru-RU','en-US')][string]$Culture,
    [Parameter(Mandatory)][string]$Binaries,
    [Parameter(Mandatory)][string]$OutputFile
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$scratch = Join-Path (Split-Path -Parent $OutputFile) "wix/$Culture"
$null = New-Item -ItemType Directory -Force -Path $scratch
$license = Join-Path $Binaries 'license.rtf'
$lines = Get-Content -LiteralPath (Join-Path $root 'LICENSE') -Raw
$body = ($lines.Trim() -replace '\\','\\' -replace '([{}])','\$1' -replace '\r?\n\r?\n','\par\par ' -replace '\r?\n',' ')
[IO.File]::WriteAllText($license, "{\rtf1\ansi\deff0{\fonttbl{\f0 Segoe UI;}}\f0\fs18 $body}", [Text.Encoding]::ASCII)
dotnet tool run wix -- build -arch x64 '@installer/extensions.rsp' `
    -culture $Culture -loc "installer/$Culture.wxl" `
    -d "ProductVersion=$Version" -b "Binaries=$Binaries" `
    -intermediateFolder $scratch -pdbtype none -o $OutputFile installer/Package.wxs
if ($LASTEXITCODE -ne 0) { throw "Could not build the $Culture MSI." }
