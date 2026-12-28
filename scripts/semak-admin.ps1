# Semakan admin Cari (Pelan 1, 2 dan 3) / Cari elevated checks (Plans 1, 2 and 3).
#
# Buka PowerShell sebagai pentadbir (klik kanan PowerShell, "Run as administrator"),
# tampal baris ini dan tekan Enter:
# Open PowerShell as administrator, paste this line and press Enter:
#
#   powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
#
# Ia membina Cari, menjalankan setiap ujian yang perlukan admin dan dua ujian
# VHD, kemudian menunjukkan ringkasan LULUS/GAGAL. Ambil masa lebih kurang
# 20 hingga 40 minit. Log penuh: C:\Users\Hariz\Projects\cari\target\semak-admin.log
# It builds Cari, runs every test that needs admin and both VHD tests, then
# shows a PASS/FAIL summary. Takes about 20 to 40 minutes. Full log above.
#
# Keluar dari Cari (menu dulang) sebelum menjalankan semak-admin. Skrip ini
# tidak pernah menghentikan pengindeks sebenar sendiri.
# Exit Cari (tray menu) before running semak-admin. This script never stops
# the real indexer itself.
#
# Untuk mengulang langkah tertentu sahaja / to repeat only some steps:
#   ... semak-admin.ps1 -Only live_updates,pengindeks
# Langkah bina sentiasa berjalan / the build steps always run.
#
# Plain ASCII on purpose (Windows PowerShell 5.1 reads it with or without a BOM).

param([string[]]$Only = @())

# With `powershell -File`, -Only 'a','b c' arrives as literal pieces
# ("'a','b" and "c'"): join them again, split on commas, drop quotes.
$Only = @((($Only -join ' ') -split ',') | ForEach-Object { $_.Trim().Trim("'", '"').Trim() } | Where-Object { $_ })

$ErrorActionPreference = 'Continue'
$repo = Split-Path -Parent $PSScriptRoot
Set-Location $repo
New-Item -ItemType Directory -Force (Join-Path $repo 'target') | Out-Null
$log = Join-Path $repo 'target\semak-admin.log'
Start-Transcript -Path $log -Force | Out-Null

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
Write-Host "Admin: $admin   Folder: $repo"
if (-not $admin) {
    Write-Host 'Perlu PowerShell admin: klik kanan PowerShell, pilih "Run as administrator", kemudian jalankan semula.'
    Write-Host 'Needs an elevated PowerShell (Run as administrator).'
    Stop-Transcript | Out-Null
    exit 2
}

# Boss's own Cari must not be running: the release steps below would talk
# to it. Never stopped from here (no henti on the real pipe): Boss exits it.
Write-Host ''
Write-Host 'Keluar dari Cari (menu dulang) sebelum menjalankan semak-admin.' -ForegroundColor Yellow
Write-Host 'Exit Cari (tray menu) before running semak-admin.' -ForegroundColor Yellow
Write-Host 'Tekan Enter untuk teruskan (atau tunggu 10 saat) / press Enter to continue (or wait 10 s)...'
$waitUntil = (Get-Date).AddSeconds(10)
try {
    while ((Get-Date) -lt $waitUntil) {
        if ([Console]::KeyAvailable) {
            if ([Console]::ReadKey($true).Key -eq 'Enter') { break }
        }
        Start-Sleep -Milliseconds 100
    }
} catch {
    # No console to read from (output redirected): just wait out the 10 s.
    $left = ($waitUntil - (Get-Date)).TotalMilliseconds
    if ($left -gt 0) { Start-Sleep -Milliseconds ([int]$left) }
}

# The build needs cargo and WinLibs (dlltool, as) on PATH; a new admin
# window may not have them yet.
$extra = @(
    (Join-Path $env:USERPROFILE '.cargo\bin'),
    (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_Microsoft.Winget.Source_8wekyb3d8bbwe\mingw64\bin')
)
foreach ($p in $extra) {
    if ((Test-Path -LiteralPath $p) -and (($env:PATH -split ';') -notcontains $p)) { $env:PATH = "$p;$env:PATH" }
}
# No test hook may leak in from this window.
foreach ($k in 'CARI_DATA_DIR', 'CARI_ROOTS', 'CARI_PIPE', 'CARI_LANG', 'CARI_TASK_FOLDER', 'CARI_RUN_VALUE') { Remove-Item "Env:\$k" -ErrorAction SilentlyContinue }

$results = @()
# Runs one step; it passes when its exit code is 0.
function Step($name, [scriptblock]$body) {
    if ($Only.Count -gt 0 -and $name -notlike 'bina *') {
        $wanted = $false
        foreach ($o in $Only) { if ($name.IndexOf($o, [StringComparison]::OrdinalIgnoreCase) -ge 0) { $wanted = $true } }
        if (-not $wanted) { return }
    }
    Write-Host ''
    Write-Host "===== $name ====="
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $global:LASTEXITCODE = 0
    try { & $body } catch { Write-Host "Ralat / error: $_"; $global:LASTEXITCODE = 99 }
    $code = $LASTEXITCODE
    $sw.Stop()
    if ($code -eq 0) { $verdict = 'LULUS' } else { $verdict = 'GAGAL' }
    Write-Host "----- $name : $verdict (exit $code, $([math]::Round($sw.Elapsed.TotalSeconds,1)) s)"
    $script:results += [pscustomobject]@{
        Langkah   = $name
        Keputusan = $verdict
        Exit      = $code
        Saat      = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    }
}

# Native output as plain text in the log (stderr lines included).
function Out-Text { process { Write-Host "$_" } }

# Runs `cargo test <args>` for elevated #[ignore] tests named by a filter.
# Passes only when cargo exits 0 AND at least one test ran: a test filter
# given under the wrong crate runs zero tests and still exits 0 (F16).
function Test-Elevated([string[]]$CargoArgs) {
    $out = @(& cargo test @CargoArgs 2>&1 | ForEach-Object { "$_" })
    $code = $LASTEXITCODE
    $out | Out-Text
    $ran = 0
    foreach ($line in $out) {
        if ($line -match 'test result: \w+\. (\d+) passed; (\d+) failed') { $ran += [int]$Matches[1] + [int]$Matches[2] }
    }
    if ($code -eq 0 -and $ran -eq 0) {
        Write-Host 'tiada ujian dijalankan (crate atau nama salah?) / no test ran (wrong crate or name?)'
        $code = 1
    }
    $global:LASTEXITCODE = $code
}

# The MFT scan's speed-up line, echoed again under the summary.
$script:speedUp = @()
function Find-SpeedUp { process { if ("$_" -match 'speed-up over the 39 s') { $script:speedUp += "$_".Trim() }; $_ } }

$exe = Join-Path $repo 'target\release\cari.exe'
# The VHD tests set CARI_DATA_DIR and CARI_PIPE, which an elevated release
# build ignores: both use the e2e build (release speed, debug assertions on,
# so the hooks are honoured).
$e2eExe = Join-Path $repo 'target\e2e\cari.exe'

Step 'bina release / build release' { cargo build --release 2>&1 | Out-Text }
Step 'bina e2e / build e2e'         { cargo build --profile e2e 2>&1 | Out-Text }

# Plan 1 and Task 13: MFT scan of C: (prints the pipelined speed-up against
# the 39 s sequential baseline; target >= 1.5x), journal, stat.
Step 'cari-ntfs live (C:)' { cargo test -p cari-ntfs --release --test live -- --ignored --nocapture --test-threads=1 2>&1 | Find-SpeedUp | Out-Text }
# Task 1: every volume loaded twice (the second time from the saved index).
Step 'cari-engine live (load_all_twice)' { cargo test -p cari-engine --release --test live -- --ignored --nocapture 2>&1 | Out-Text }
# Task 6: a new file is seen within 1 s in fast mode; stop < 2 s.
Step 'cari-engine live_updates' { cargo test -p cari-engine --release --test live_updates -- --ignored --nocapture 2>&1 | Out-Text }
# Task 7: the protected <data>\indexer folder and its DACL.
Step 'cari-win secure_dir' { Test-Elevated -CargoArgs @('-p', 'cari-win', '--lib', '--', '--ignored', '--nocapture', 'protected_dir_is_made_and_remade_with_the_expected_dacl') }
# Plan 3. Each test on the crate that holds it; Test-Elevated fails a step
# that ran no test.
# Task 6: a new folder in Program Files counts as protected.
Step 'cari-win install (Program Files dilindungi / protected)' { Test-Elevated -CargoArgs @('-p', 'cari-win', '--lib', '--', '--ignored', '--nocapture', 'fresh_install_dir_is_protected') }
# Task 6: register, run and delete a logon task (in \CariTest\<pid>, never
# the real \Cari\<SID> task).
Step 'cari-shell autostart (tugas / task)' { Test-Elevated -CargoArgs @('-p', 'cari-shell', '--lib', '--', '--ignored', '--nocapture', 'register_run_delete_roundtrip') }
# Final review M4: the task folder is admin-only, made so or reset to it
# (in \CariTest\<pid>-folder, never the real \Cari).
Step 'cari-shell autostart (folder tugas admin / admin-only task folder)' { Test-Elevated -CargoArgs @('-p', 'cari-shell', '--lib', '--', '--ignored', '--nocapture', 'task_folder_is_admin_only') }
# Task 7: an admin-owned protected folder is removed by remove_all.
Step 'cari-win secure_dir remove_all' { Test-Elevated -CargoArgs @('-p', 'cari-win', '--lib', '--', '--ignored', '--nocapture', 'remove_all_deletes_a_protected_dir') }
# Task 9: the user can read the update state file in the protected folder.
Step 'cari-cli indexer (fail keadaan / state file)' { Test-Elevated -CargoArgs @('-p', 'cari-cli', '--test', 'indexer', '--', '--ignored', '--nocapture', 'state_file_in_the_protected_folder_is_readable_by_the_user') }
# Task 9: a file symbolic link is refused when reading a user file.
Step 'cari-win userfile (pautan simbolik / symlink)' { Test-Elevated -CargoArgs @('-p', 'cari-win', '--lib', '--', '--ignored', '--nocapture', 'a_file_symlink_is_refused') }
# Not here, because they need a person: cari-shell launch_indexer_elevated_asks_uac
# (answers UAC) and tray_by_hand (clicks the tray). See docs\manual-checklist-pelan-2.md.

Step 'e2e VHD (CLI)'          { & (Join-Path $repo 'scripts\e2e-vhd.ps1') -Exe $e2eExe 2>&1 | Out-Text }
Step 'e2e pengindeks / indexer' { & (Join-Path $repo 'scripts\e2e-indexer.ps1') -Exe $e2eExe -ReleaseExe $exe 2>&1 | Out-Text }

# The real thing, release build: the volumes are loaded here (Cari was
# exited above). No reindex here: it would rewrite Boss's real index files.
Step 'status (release)'        { & $exe status 2>&1 | Out-Text }
$desk = [Environment]::GetFolderPath('Desktop')
$testName = 'ujian-cari-' + [guid]::NewGuid().ToString('N')
$test = Join-Path $desk "$testName.txt"
Set-Content -Path $test -Value 'ujian cari'
Start-Sleep -Seconds 2
Step 'cari ujian-cari (fail baharu di Desktop / new file on the Desktop)' {
    $o = @(& $exe cari $testName 2>&1 | ForEach-Object { "$_" })
    $code = $LASTEXITCODE
    $o | Out-Text
    if ($code -eq 0 -and -not ($o -contains $test)) { Write-Host "tidak dijumpai / not found: $test"; $code = 1 }
    $global:LASTEXITCODE = $code
}
Remove-Item $test -ErrorAction SilentlyContinue

# A filter that picked no test step must not read as a pass.
if ($Only.Count -gt 0 -and @($results | Where-Object { $_.Langkah -notlike 'bina *' }).Count -eq 0) {
    $script:results += [pscustomobject]@{
        Langkah   = "-Only '$($Only -join "','")' tiada langkah sepadan / matched no step"
        Keputusan = 'GAGAL'
        Exit      = 1
        Saat      = 0
    }
}

Write-Host ''
Write-Host '===== RINGKASAN / SUMMARY ====='
$results | Format-Table -AutoSize | Out-Host
if ($script:speedUp.Count -gt 0) {
    $script:speedUp | ForEach-Object { Write-Host "Imbasan MFT C: / MFT scan of C: $_" }
} else {
    Write-Host 'Imbasan MFT C: tiada baris speed-up / MFT scan of C: no speed-up line (see the cari-ntfs step).'
}
$failed = @($results | Where-Object { $_.Keputusan -ne 'LULUS' })
if ($failed.Count -eq 0) {
    Write-Host "SEMUA LULUS: $($results.Count) daripada $($results.Count) langkah berjaya. / ALL PASSED." -ForegroundColor Green
} else {
    Write-Host "$($failed.Count) daripada $($results.Count) langkah GAGAL: $(($failed | ForEach-Object { $_.Langkah }) -join ', ')" -ForegroundColor Red
    Write-Host "Sila hantar fail log ini kepada pembangun / please send this log file: $log" -ForegroundColor Red
}
Write-Host 'Semakan manual (perlu orang): docs\manual-checklist-pelan-2.md dan docs\manual-checklist-pelan-3.md / manual checks for a person.'
Stop-Transcript | Out-Null
Write-Host "Log: $log"
if ($failed.Count -gt 0) { exit 1 }
exit 0
