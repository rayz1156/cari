# Cari

*English below.*

## Bahasa Melayu

Cari ialah alat carian fail pantas untuk Windows 10 (1809+) dan 11. Ia
mengindeks setiap volum: mod laju membaca `$MFT` dan mengikuti USN Journal
(perlu pentadbir), mod perlahan berjalan melalui folder. Indeks disimpan ke
cakera, jadi carian seterusnya hanya mengejar perubahan. Tiada akses
rangkaian, tiada telemetri, tiada kebergantungan masa jalan.

### Bina

Laptop ini memakai rantai alat `x86_64-pc-windows-gnu` (tiada Visual Studio
C++ Build Tools). `rust-toolchain.toml` memilihnya secara automatik; rustup
memasangnya jika belum ada. CRT dipautkan secara statik melalui
`.cargo/config.toml`.

Binaan memerlukan WinLibs MinGW-w64 (menyediakan `dlltool` dan `as`). Pasang
sekali, kemudian buka terminal baharu supaya PATH dikemas kini:

```powershell
winget install BrechtSanders.WinLibs.POSIX.UCRT --scope user
```

```powershell
cargo build --release          # target\release\cari.exe
cargo test --workspace
```

### Guna

```powershell
cari cari laporan lnpt              # semua perkataan dalam nama (AND)
cari cari "ext:docx;pdf" lnpt       # sambungan fail
cari cari "size:>100mb"             # saiz (saiz:<1kb, size:1mb..5mb)
cari cari "dm:2026-12" laporan      # tarikh ubah (ubah:, modified:; cipta:, created:)
cari cari "path:Downloads" "*.zip"  # padan laluan penuh; wildcard
cari cari "laporan | draf" !lama    # atau, bukan
cari cari "/^IMG_\d+\.jpg$/"        # regex
cari cari laporan --json            # satu objek JSON setiap baris (NDJSON)
cari cari laporan --limit 0 --sort size --desc
cari status                         # keadaan indeks setiap volum
cari indeks-semula                  # bina semula indeks setiap volum
```

Alias English: `search`, `reindex`, `--all`, `--system`.

- `--semua` menunjukkan juga folder peribadi pengguna lain,
  `System Volume Information`, `$Recycle.Bin` milik akaun lain dan
  `C:\Windows\CSC`, yang disembunyikan secara lalai (privasi).
- `--sistem` menunjukkan juga fail sistem dan fail metadata NTFS (`$MFT`...).
- Kod keluar: `0` ada hasil (atau arahan berjaya), `1` tiada hasil, `2` ralat.
- Bahasa: BM jika bahasa antara muka Windows ialah Melayu, atau `CARI_LANG=ms`;
  `CARI_LANG=en` memaksa English.

**Mod laju perlu pentadbir.** Tanpa pentadbir, Cari berjalan melalui folder
pada larian pertama atau `indeks-semula`, kemudian memakai indeks tersimpan
yang mungkin lapuk (ringkasan menyebut "mod perlahan").

### Folder data

Fail indeks bernama `index-<nombor siri volum, 8 digit hex>.bin`, dalam:

1. folder `cari.exe` sendiri, jika fail `cari.portable` wujud di sebelahnya
   (mod portable);
2. jika tidak, `%LOCALAPPDATA%\Cari\`.

### Ujian hujung ke hujung

`scripts\e2e-vhd.ps1` mencipta VHDX NTFS sementara 512 MB, mengisinya
(5,000 fail, nama Unicode, laluan 300 aksara, pautan keras, fail 50 MB,
gelung junction), dan menguji indeks semula, carian, kejar USN, journal
dipadam dan journal kecil yang berbalut. Jalankan daripada PowerShell
pentadbir:

```powershell
cargo build --release
.\scripts\e2e-vhd.ps1 -Exe target\release\cari.exe
```

Setiap semakan mencetak PASS atau FAIL; kod keluar 0 hanya jika semua lulus.
VHDX dan folder data sementara sentiasa dipadam. Cari mengindeks **setiap**
volum, bukan VHD sahaja, jadi larian pertama mengimbas semula semua volum
dan keseluruhan skrip mengambil masa beberapa minit.

## English

Cari is a fast file search tool for Windows 10 (1809+) and 11. It indexes
every volume: fast mode reads the `$MFT` and follows the USN Journal (needs
administrator rights), slow mode walks the folders. The index is saved to
disk, so later searches only catch up on changes. No network access, no
telemetry, no runtime dependencies.

### Build

This machine uses the `x86_64-pc-windows-gnu` toolchain (no Visual Studio C++
Build Tools). `rust-toolchain.toml` selects it automatically; rustup installs
it if missing. The CRT is linked statically through `.cargo/config.toml`.

Building needs WinLibs MinGW-w64 (provides `dlltool` and `as`). Install it
once, then open a new terminal so PATH is updated:

```powershell
winget install BrechtSanders.WinLibs.POSIX.UCRT --scope user
```

```powershell
cargo build --release          # target\release\cari.exe
cargo test --workspace
```

### Usage

```powershell
cari search report lnpt               # every word in the name (AND)
cari search "ext:docx;pdf" lnpt       # file extension
cari search "size:>100mb"             # size (size:<1kb, size:1mb..5mb)
cari search "modified:2026-12" report # modified date (dm:, ubah:; created:, cipta:)
cari search "path:Downloads" "*.zip"  # match the full path; wildcards
cari search "report | draft" !old     # or, not
cari search "/^IMG_\d+\.jpg$/"        # regex
cari search report --json             # one JSON object per line (NDJSON)
cari search report --limit 0 --sort size --desc
cari status                           # index status of each volume
cari reindex                          # rebuild every volume's index
```

The Malay names work too: `cari`, `indeks-semula`, `--semua`, `--sistem`.

- `--all` also shows other users' private folders, `System Volume
  Information`, other accounts' `$Recycle.Bin` folders and `C:\Windows\CSC`,
  which are hidden by default (privacy).
- `--system` also shows system files and NTFS metadata files (`$MFT`...).
- Exit codes: `0` results (or the command succeeded), `1` no results, `2` error.
- Language: Malay when the Windows UI language is Malay, or `CARI_LANG=ms`;
  `CARI_LANG=en` forces English.

**Fast mode needs administrator rights.** Without them Cari walks the folders
on the first run or on `reindex`, then uses the saved index, which may be out
of date (the summary says "slow mode").

### Data folder

Index files are named `index-<volume serial, 8 hex digits>.bin`, in:

1. the folder of `cari.exe` itself, when a file `cari.portable` sits beside
   it (portable mode);
2. otherwise `%LOCALAPPDATA%\Cari\`.

### End-to-end test

`scripts\e2e-vhd.ps1` creates a temporary 512 MB NTFS VHDX, fills it (5,000
files, a Unicode name, a 300-character path, a hard link, a 50 MB file, a
junction loop) and tests reindexing, search, USN catch-up, a deleted journal
and a small journal that wraps. Run it from an elevated PowerShell:

```powershell
cargo build --release
.\scripts\e2e-vhd.ps1 -Exe target\release\cari.exe
```

Every check prints PASS or FAIL; the exit code is 0 only when all pass. The
VHDX and the temporary data folder are always removed. Cari indexes **every**
volume, not only the VHD, so the first run rescans all of them and the whole
script takes a few minutes.
