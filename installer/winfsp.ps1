param([Parameter(Mandatory)][string]$Root)
$ErrorActionPreference = 'Stop'
$name = 'winfsp-2.2.26323.msi'
$msi = Join-Path $Root "target/$name"
$null = New-Item -ItemType Directory -Force -Path (Split-Path -Parent $msi)
if (!(Test-Path -LiteralPath $msi)) {
    Invoke-WebRequest "https://github.com/winfsp/winfsp/releases/download/v2.2/$name" -OutFile $msi
}
if ((Get-FileHash -LiteralPath $msi).Hash -ne '36CE01F9EEDBBE6842B7FB4BEDC79D7D4F71983E8ACEB6877B46A07B331C7E19' -or
    (Get-AuthenticodeSignature -LiteralPath $msi).Status -ne 'Valid') {
    throw 'WinFsp package verification failed.'
}
$stage = Join-Path $Root 'target/winfsp-sdk'
$sdk = Join-Path $stage 'DYNAMIC'
if (!(Test-Path -LiteralPath (Join-Path $sdk 'inc/winfsp/winfsp.h'))) {
    $null = New-Item -ItemType Directory -Force -Path $stage
    $extraction = Start-Process msiexec.exe -WindowStyle Hidden -Wait -PassThru -ArgumentList "/a `"$msi`" /qn /norestart TARGETDIR=`"$stage`""
    if ($extraction.ExitCode -ne 0) { throw "WinFsp SDK extraction failed: $($extraction.ExitCode)" }
}
[pscustomobject]@{ Msi = $msi; Sdk = $sdk }
