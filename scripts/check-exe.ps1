# Checks a built cari.exe: at most 10 MiB, no C runtime imported other than
# msvcrt.dll, and the version information embedded by crates/cari-cli/build.rs. Needs binutils' objdump (on PATH, or from the WinLibs winget
# package). Exit code 1 on failure.
#
#   powershell -File scripts\check-exe.ps1 [path\to\cari.exe]
param([string]$Path = (Join-Path $PSScriptRoot '..\target\release\cari.exe'))

$ErrorActionPreference = 'Stop'
$maxBytes = 10485760
$forbidden = '^(ucrtbase|api-ms-win-crt-|vcruntime|msvcp|msvcr\d|libgcc|libstdc|libwinpthread)'

function Stop-Check([string]$why) {
    Write-Host "check-exe: FAIL: $why"
    exit 1
}

if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { Stop-Check "no such file: $Path" }
$exe = (Resolve-Path -LiteralPath $Path).ProviderPath

$objdump = (Get-Command objdump.exe -ErrorAction SilentlyContinue | Select-Object -First 1).Source
if (-not $objdump) {
    $winlibs = 'Microsoft\WinGet\Packages\BrechtSanders.WinLibs*\mingw64\bin\objdump.exe'
    $objdump = Get-Item (Join-Path $env:LOCALAPPDATA $winlibs) -ErrorAction SilentlyContinue |
        Select-Object -First 1 -ExpandProperty FullName
}
if (-not $objdump) { Stop-Check 'objdump.exe not found' }

$dump = & $objdump -p $exe
if ($LASTEXITCODE -ne 0) { Stop-Check "objdump failed with exit code $LASTEXITCODE" }
$dlls = @($dump | ForEach-Object { if ($_ -match 'DLL Name:\s*(\S+)') { $Matches[1] } } | Sort-Object -Unique)
# No imports at all means the dump was not understood, not that all is well.
if ($dlls.Count -eq 0) { Stop-Check 'no imported DLL found in the objdump output' }

$size = (Get-Item -LiteralPath $exe).Length
Write-Host "check-exe: $exe"
Write-Host "size: $size bytes (limit $maxBytes)"
Write-Host "imports: $($dlls -join ', ')"

$info = (Get-Item -LiteralPath $exe).VersionInfo
Write-Host "version info: $($info.ProductName) $($info.ProductVersion), $($info.CompanyName), '$($info.FileDescription)'"

if ($size -gt $maxBytes) { Stop-Check "larger than $maxBytes bytes" }
if ($info.ProductName -cne 'Cari' -or $info.CompanyName -cne 'Dr Hariz' -or $info.OriginalFilename -cne 'cari.exe' -or
    $info.ProductVersion -notmatch '^\d+\.\d+\.\d+') {
    Stop-Check 'version information missing or wrong (crates/cari-cli/build.rs)'
}
$bad = @($dlls | Where-Object { $_ -match $forbidden })
if ($bad.Count -gt 0) { Stop-Check "forbidden C runtime: $($bad -join ', ')" }
Write-Host 'check-exe: OK'
