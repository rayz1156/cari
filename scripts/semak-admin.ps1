# Semakan admin Cari Plan 1 / Cari Plan 1 elevated checks.
# Jalankan dalam PowerShell admin / run from an elevated PowerShell:
#   powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
# Log: C:\Users\Hariz\Projects\cari\target\semak-admin.log

$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo
New-Item -ItemType Directory -Force (Join-Path $repo 'target') | Out-Null
$log = Join-Path $repo 'target\semak-admin.log'
Start-Transcript -Path $log -Force | Out-Null

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Write-Host "Admin: $admin   Folder: $repo"
if (-not $admin) {
    Write-Host 'Perlu PowerShell admin (Run as administrator). / Needs an elevated PowerShell.'
    Stop-Transcript | Out-Null
    exit 2
}

$results = @()
function Step($name, [scriptblock]$body) {
    Write-Host ''
    Write-Host "===== $name ====="
    $sw = [Diagnostics.Stopwatch]::StartNew()
    & $body
    $code = $LASTEXITCODE
    $sw.Stop()
    Write-Host "----- $name : exit $code ($([math]::Round($sw.Elapsed.TotalSeconds,1)) s)"
    $script:results += [pscustomobject]@{ Langkah = $name; Exit = $code; Saat = [math]::Round($sw.Elapsed.TotalSeconds,1) }
}

$exe = Join-Path $repo 'target\release\cari.exe'
# The VHD test sets CARI_DATA_DIR, which an elevated release build ignores.
$debugExe = Join-Path $repo 'target\debug\cari.exe'

Step 'build release'       { cargo build --release 2>&1 | Out-Host }
Step 'build debug'         { cargo build 2>&1 | Out-Host }
Step 'live cari-ntfs'      { cargo test -p cari-ntfs --release --test live -- --ignored --nocapture --test-threads=1 2>&1 | Out-Host }
Step 'live cari-engine (1)' { cargo test -p cari-engine --release -- --ignored --nocapture 2>&1 | Out-Host }
Step 'live cari-engine (2)' { cargo test -p cari-engine --release -- --ignored --nocapture 2>&1 | Out-Host }
Step 'e2e VHD'             { & (Join-Path $repo 'scripts\e2e-vhd.ps1') -Exe $debugExe 2>&1 | Out-Host }
Step 'indeks-semula'       { & $exe indeks-semula 2>&1 | Out-Host }
Step 'status'              { & $exe status 2>&1 | Out-Host }
Step 'cari ext:docx lnpt'  { & $exe cari 'ext:docx lnpt' --limit 20 2>&1 | Out-Host }

$desk = [Environment]::GetFolderPath('Desktop')
$test = Join-Path $desk 'ujian-cari.txt'
Set-Content -Path $test -Value 'ujian cari'
Step 'cari ujian-cari (selepas cipta fail)' { & $exe cari 'ujian-cari' 2>&1 | Out-Host }
Remove-Item $test -ErrorAction SilentlyContinue

Write-Host ''
Write-Host '===== RINGKASAN / SUMMARY ====='
$results | Format-Table -AutoSize | Out-Host
Stop-Transcript | Out-Null
Write-Host "Log: $log"
