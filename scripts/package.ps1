# Builds the two downloads for ordinary users from a folder holding cari.exe
# and THIRD_PARTY_LICENSES.html:
#   Cari-<version>-portable.zip  a Cari\ folder: cari.exe, cari.portable,
#                                BACA-SAYA.txt, LICENSE.txt, licences
#   Cari-Setup-<version>.exe     per-user installer (installer\cari.iss)
#
#   powershell -ExecutionPolicy Bypass -File scripts\package.ps1 -Dist dist -Version 0.2.1 -Iscc <path to ISCC.exe>
#
# Used by .github/workflows/release.yml and for local builds. Plain ASCII on
# purpose (Windows PowerShell 5.1 reads it with or without a BOM).

param(
    [Parameter(Mandatory = $true)][string]$Dist,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Iscc,
    [string]$Out = ''
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$Dist = (Resolve-Path -LiteralPath $Dist).Path
if (-not $Out) { $Out = $Dist }
New-Item -ItemType Directory -Force -Path $Out | Out-Null
$Out = (Resolve-Path -LiteralPath $Out).Path
if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "version '$Version' is not x.y.z" }

$exe = Join-Path $Dist 'cari.exe'
$licences = Join-Path $Dist 'THIRD_PARTY_LICENSES.html'
foreach ($f in @($exe, $licences, (Join-Path $repo 'LICENSE'), (Join-Path $repo 'installer\BACA-SAYA.txt'), (Join-Path $repo 'installer\cari.iss'), $Iscc)) {
    if (-not (Test-Path -LiteralPath $f -PathType Leaf)) { throw "missing: $f" }
}
$exeHash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash

# Portable zip, built from a staging folder outside the repository.
$zipName = "Cari-$Version-portable.zip"
$zip = Join-Path $Out $zipName
$stage = Join-Path ([IO.Path]::GetTempPath()) ('cari-pkg-' + [guid]::NewGuid().ToString('N'))
$folder = Join-Path $stage 'Cari'
New-Item -ItemType Directory -Force -Path $folder | Out-Null
try {
    Copy-Item -LiteralPath $exe -Destination (Join-Path $folder 'cari.exe')
    [IO.File]::WriteAllBytes((Join-Path $folder 'cari.portable'), [byte[]]@())
    Copy-Item -LiteralPath (Join-Path $repo 'installer\BACA-SAYA.txt') -Destination (Join-Path $folder 'BACA-SAYA.txt')
    Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination (Join-Path $folder 'LICENSE.txt')
    Copy-Item -LiteralPath $licences -Destination (Join-Path $folder 'THIRD_PARTY_LICENSES.html')
    if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
    Add-Type -AssemblyName System.IO.Compression
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    # Entries named with '/' by hand: Windows PowerShell 5.1's
    # CreateFromDirectory writes 'Cari\cari.exe', which some unzip tools
    # do not treat as a folder.
    $archive = [IO.Compression.ZipFile]::Open($zip, [IO.Compression.ZipArchiveMode]::Create)
    try {
        foreach ($f in @(Get-ChildItem -LiteralPath $folder -File | Sort-Object Name)) {
            [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $f.FullName, "Cari/$($f.Name)", [IO.Compression.CompressionLevel]::Optimal)
        }
    } finally {
        $archive.Dispose()
    }
} finally {
    Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
}

# The exe inside the zip is the one given.
$archive = [IO.Compression.ZipFile]::OpenRead($zip)
try {
    $names = @($archive.Entries | ForEach-Object { $_.FullName })
    $want = @('Cari/BACA-SAYA.txt', 'Cari/LICENSE.txt', 'Cari/THIRD_PARTY_LICENSES.html', 'Cari/cari.exe', 'Cari/cari.portable')
    $missing = @($want | Where-Object { $names -notcontains $_ })
    if ($missing.Count -gt 0) { throw "zip lacks: $($missing -join ', ') (has: $($names -join ', '))" }
    $entry = $archive.GetEntry('Cari/cari.exe')
    $sha = [Security.Cryptography.SHA256]::Create()
    $s = $entry.Open()
    try { $inZip = ([BitConverter]::ToString($sha.ComputeHash($s))) -replace '-', '' } finally { $s.Dispose() }
    if ($inZip -ne $exeHash) { throw "cari.exe in the zip ($inZip) is not the one given ($exeHash)" }
} finally {
    $archive.Dispose()
}

# Installer.
$setupName = "Cari-Setup-$Version.exe"
$setup = Join-Path $Out $setupName
if (Test-Path -LiteralPath $setup) { Remove-Item -LiteralPath $setup -Force }
& $Iscc /Q "/DAppVersion=$Version" "/DSrcDir=$Dist" "/DOutDir=$Out" (Join-Path $repo 'installer\cari.iss')
if ($LASTEXITCODE -ne 0) { throw "ISCC exited with $LASTEXITCODE" }
if (-not (Test-Path -LiteralPath $setup -PathType Leaf)) { throw "ISCC made no $setupName" }

foreach ($f in @($zip, $setup)) {
    $i = Get-Item -LiteralPath $f
    Write-Host ("{0}  {1:N1} MB" -f $i.Name, ($i.Length / 1MB))
}
