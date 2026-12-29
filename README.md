# Cari

*English below.*

## Bahasa Melayu

Cari ialah alat carian fail pantas untuk Windows 10 (1809+) dan 11. Ia
mengindeks setiap volum: mod laju membaca `$MFT` dan mengikuti USN Journal
(perlu pentadbir), mod perlahan berjalan melalui folder. Indeks disimpan ke
cakera, jadi carian seterusnya hanya mengejar perubahan. Tiada telemetri,
tiada kebergantungan masa jalan; satu-satunya akses rangkaian ialah semakan
kemas kini sekali sehari yang boleh dimatikan (lihat **Kemas kini**).

### Muat turun

Dari [GitHub Releases](https://github.com/rayz1156/cari/releases/latest),
pilih satu:

- **`Cari-Setup-<versi>.exe`** (disyorkan untuk kebanyakan orang): klik dua
  kali, tiada pentadbir. Cari dipasang ke
  `%LOCALAPPDATA%\Programs\Cari`, dengan pintasan Start menu (dan desktop
  jika ditanda), dan boleh dibuang dari Settings → Apps. Ia mengemas kini
  dirinya sendiri.
- **`Cari-<versi>-portable.zip`**: keluarkan folder `Cari` ke mana-mana
  tempat yang boleh ditulis (contohnya pemacu USB) dan jalankan `cari.exe`.
  Fail `cari.portable` di dalamnya menyimpan tetapan dan indeks dalam
  folder itu sendiri. Untuk membuang, padam folder itu.
- **`cari.exe`**: exe tunggal yang sama, tanpa folder atau pintasan.

Ketiga-tiganya mengandungi `cari.exe` yang sama.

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
cari henti                          # hentikan pengindeks
```

Alias English: `search`, `reindex`, `stop`, `--all`, `--system`.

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

### Tetingkap carian

Klik dua kali `cari.exe` (tanpa argumen) untuk membuka tetingkap carian.
Tiada tetingkap konsol yang kekal terbuka. Tetingkap berjalan sebagai
pengguna biasa; ia meminta pengindeks berjalan sebagai pentadbir (satu
gesaan UAC pada pelancaran pertama) supaya setiap volum kekal dalam mod laju.

- **Kekunci pantas:** `Ctrl+Alt+Space` menunjukkan atau menyembunyikan
  tetingkap dari mana-mana aplikasi (boleh ditukar dalam Tetapan).
- **Kekunci dalam senarai hasil:**

  | Kekunci | Tindakan |
  |---|---|
  | `Enter` | buka fail dengan program lalainya (paling banyak 16 sekali gus) |
  | `Ctrl+Enter` | buka Explorer dengan fail itu dipilih |
  | `Ctrl+C` | salin fail (tampal dalam folder Explorer) |
  | `Ctrl+Shift+C` | salin laluan sebagai teks |
  | `Delete` | hantar ke Tong Kitar Semula |
  | `↑` `↓` `PgUp` `PgDn` `Home` `End`, `Shift`+anak panah | gerak dan pilih |
  | `Ctrl+A` | pilih semua |
  | `Esc` | sembunyikan tetingkap |

  Klik kanan hasil untuk menu Explorer sebenar; seret hasil ke folder
  Explorer atau aplikasi lain. Klik tajuk lajur untuk menyusun.
- **Dulang sistem:** ikon kanta pembesar. Klik kiri menunjukkan tetingkap;
  klik kanan memberi Tunjuk, Tetapan dan Keluar. Butang X hanya
  menyembunyikan tetingkap; **Keluar** menutup tetingkap, dulang dan
  pengindeks.
- **Label mod perlahan:** jika UAC ditolak atau akaun bukan pentadbir,
  tetingkap mencari sendiri dalam mod perlahan dan menunjukkan baris kuning
  "Mod perlahan: jalankan sebagai pentadbir untuk kelajuan penuh" dengan
  butang **Jalankan sebagai pentadbir**. "Pengindeks terputus;
  menyambung semula…" bermaksud pengindeks berhenti; tetingkap menyambung
  semula atau beralih ke mod perlahan sendiri.
- Tetapan (⚙ atau menu dulang): bahasa, kekunci pantas, mula bersama
  Windows, kemas kini automatik, volum dan folder yang dikecualikan, papar
  fail sistem, papar semua fail, dan butang **Buang Cari dari komputer
  ini**. Disimpan dalam `settings.toml` dalam folder data.

### Pengindeks

`cari.exe --indexer` ialah pengindeks yang berjalan lama (tetingkap
melancarkannya melalui UAC). Ia memegang paip `\\.\pipe\cari-<SID anda>`,
memastikan setiap volum terkini (perubahan kelihatan dalam masa kurang
1 saat dalam mod laju) dan menjawab tetingkap serta baris arahan. Arahan
`cari cari`, `status` dan `indeks-semula` bertanya kepada pengindeks dahulu;
jika ia tidak berjalan, indeks dimuatkan terus seperti biasa. Baris arahan
tidak pernah melancarkan pengindeks (tiada UAC).

**Hentikan pengindeks:**

```powershell
cari henti        # atau: cari stop
```

Pengindeks menyimpan indeks dahulu, kemudian keluar (biasanya dalam masa
kurang 3 saat untuk indeks bersaiz biasa; indeks yang sangat besar, atau
indeks-semula yang sedang berjalan dan perlu dibatalkan dahulu, boleh
mengambil masa lebih lama, dan `cari henti` menunggu sehingga 60 saat). Kod keluar: `0` dihentikan, `1` tiada pengindeks berjalan,
`2` ralat. Menu dulang **Keluar** melakukan perkara yang sama. Pengindeks
daripada versi Cari yang lain juga dihentikan (tetingkap kemudian
melancarkan pengindeks baharu).

Jika pengindeks gagal semasa bermula, ia keluar dengan kod `3` dan menulis
sebabnya (baris `FATAL pid <nombor>: …`) dalam `cari-indexer-user.log` di
folder data. Tetingkap yang melancarkannya memaparkan sebab itu. Fail ini
boleh ditulis oleh pengguna, jadi pengindeks pentadbir tidak pernah
membacanya.

**Letak `cari.exe` dalam folder yang anda tidak boleh tulis** (contohnya
`C:\Program Files\Cari\`) untuk mod laju. Pengindeks berjalan sebagai
pentadbir, dan Windows memuatkan sesetengah DLL dari folder exe dahulu:
DLL yang diletakkan oleh program biasa di sebelah `cari.exe` (contohnya
dalam folder Muat Turun) akan berjalan sebagai pentadbir. Mod perlahan
(tanpa UAC) tidak terjejas.

Tetingkap tidak sepatutnya berjalan sebagai pentadbir. Jika ia bermula
begitu, ia memaparkan notis: menyeret fail keluar tidak berfungsi, dan
fail yang dibuka juga berjalan sebagai pentadbir. Ia tidak melancarkan
dirinya semula.

### Folder data

Fail indeks bernama `index-<nombor siri volum, 8 digit hex>.bin`, dalam:

1. folder `cari.exe` sendiri, jika fail `cari.portable` wujud di sebelahnya
   (mod portable);
2. jika tidak, `%LOCALAPPDATA%\Cari\`.

Folder yang sama menyimpan `settings.toml` dan log tempatan (`cari-ui.log`,
diputar pada 1 MB × 3). Pengindeks pentadbir menyimpan fail indeks dan
`cari.log` dalam subfolder dilindungi `indexer\`. Jika volum folder data
tidak menyimpan ACL (FAT atau exFAT, contohnya salinan portable pada pemacu
USB), folder dilindungi itu tidak boleh wujud di sana, jadi ia diletakkan
di `%LOCALAPPDATA%\Cari\indexer\`.

### Mula bersama Windows

Tetapan → **Mula bersama Windows**. Pilihan ini hanya untuk ahli kumpulan
Administrators; bagi akaun lain ia dimatikan dengan pembayang. Apabila
ditanda, satu gesaan UAC muncul (sekali sahaja), kemudian Cari:

- menyalin `cari.exe` yang sedang berjalan ke `C:\Program Files\Cari\cari.exe`,
  folder yang hanya boleh ditulis oleh pentadbir;
- mendaftar tugas Task Scheduler `\Cari\<SID anda>` yang memulakan
  `"C:\Program Files\Cari\cari.exe" --indexer` sebagai pentadbir apabila anda
  log masuk;
- menulis nilai Run `Cari` dalam HKCU =
  `"C:\Program Files\Cari\cari.exe" --hidden`, yang membuka ikon dulang
  sahaja, tanpa tetingkap.

Selepas itu tiada UAC pada setiap log masuk, dan pengindeks berjalan dalam
mod laju. Tetingkap juga memulakan pengindeks melalui tugas itu, jadi tiada
UAC. Salinan dalam Program Files memakai folder data `%LOCALAPPDATA%\Cari`
(bukan mod portable); tetapan semasa disalin ke sana jika belum ada.

**Matikan:** buang tanda pada pilihan yang sama (satu UAC). Tugas, nilai Run
dan folder `C:\Program Files\Cari` dibuang. Jika exe itu sedang digunakan,
folder dibuang selepas komputer dimulakan semula. Jika pentadbir lain pada
PC yang sama masih memakai pilihan ini, salinan dalam Program Files
dikekalkan untuk mereka.

### Kemas kini

Cari menyemak kemas kini 2 minit selepas bermula, kemudian paling kerap
sekali setiap 24 jam (6 jam selepas semakan yang gagal). Matikan dengan
Tetapan → **Kemas kini automatik**.

- Versi baharu dipasang hanya jika tandatangan minisign (Ed25519) sah bagi
  kunci awam yang terbenam dalam `cari.exe`, dan tandatangan itu menamakan
  versi tersebut. Versi yang lebih lama atau sama tidak pernah dipasang.
- Exe baharu diletakkan di tempat yang lama (yang lama menjadi
  `cari.old.exe` dan dipadam pada permulaan seterusnya), dan ia berjalan
  pada permulaan seterusnya. Bar status menunjukkan satu baris sahaja:
  "Dikemas kini ke 1.2.0". Tiada dialog.
- Salinan portable mengemas kini dirinya sendiri. Salinan dalam Program
  Files dikemas kini oleh pengindeks pentadbir; tetingkap yang berjalan dari
  situ tidak memakai rangkaian.
- Jika folder exe tidak boleh ditulis, kemas kini dilangkau secara senyap
  dan log mencatat `update: skipped (folder not writable)`.
- Binaan sendiri (tanpa `CARI_UPDATE_REPO` semasa membina) tidak pernah
  memakai rangkaian.

**Apa yang dihantar:** setiap semakan ialah satu HTTPS GET ke
`api.github.com` (`/repos/<pemilik>/cari/releases/latest`), dengan
User-Agent tetap `cari-update` (tanpa nombor versi), tanpa kuki, tanpa log
masuk dan tanpa query string. Hanya apabila ada versi lebih baharu, dua GET
lagi memuat turun `cari.exe` dan `cari.exe.minisig` dari halaman keluaran
GitHub (`github.com`, yang mengalih ke pelayan fail GitHub, juga melalui
HTTPS). Tiada apa-apa lagi dihantar. Hanya HTTPS dengan TLS 1.2 atau lebih
baharu.

### Buang

- Dipasang dengan `Cari-Setup`: Settings → Apps → **Cari** → Uninstall.
  Jika mula bersama Windows dihidupkan, matikannya dalam Cari dahulu
  (pemasang akan mengingatkan).
- Tetapan → **Buang Cari dari komputer ini** (klik dua kali; satu UAC):
  membuang mula bersama Windows (tugas, nilai Run, salinan dalam Program
  Files) dan folder indeks dilindungi `indexer\`, yang tidak boleh dipadam
  oleh pengguna biasa.
- Atau dari terminal pentadbir: `cari buang` (alias `uninstall`). Tanpa
  pentadbir ia hanya membuang nilai Run, dan keluar dengan kod `2` jika
  tugas atau folder dilindungi masih ada.
- Kemudian padam sendiri folder data (`%LOCALAPPDATA%\Cari`), atau folder
  portable bersama `cari.exe`.

### Sahkan muat turun

Setiap keluaran di GitHub Releases mempunyai `cari.exe`,
`Cari-Setup-<versi>.exe`, `Cari-<versi>-portable.zip` (setiap satu dengan
fail `.minisig`), `SHA256SUMS.txt` dan `THIRD_PARTY_LICENSES.html`.
Tandatangan pemasang dan zip menamakan fail itu
(`Trusted comment: cari <versi> <nama fail>`). Sahkan `cari.exe` dengan minisign (`winget install jedisct1.minisign`), dari
folder muat turun:

```powershell
minisign -Vm cari.exe -P <kunci dari keys/minisign.pub>
```

`<kunci dari keys/minisign.pub>` ialah baris kedua fail itu (bermula dengan
`RW`). Jangkaan: `Signature and comment signature verified` dan
`Trusted comment: cari <versi> x86_64-pc-windows-gnu`.

### SmartScreen

Keluaran awal tidak ditandatangani dengan sijil tandatangan kod, jadi
Windows SmartScreen mungkin memaparkan "Windows protected your PC" kali
pertama `cari.exe` dijalankan. Sahkan muat turun dahulu (di atas), kemudian
klik **More info** → **Run anyway**. Permohonan tandatangan kod percuma
untuk projek sumber terbuka sedang dibuat (lihat **Dasar tandatangan kod**).

### Dasar tandatangan kod

Keluaran Windows dibina oleh GitHub Actions daripada kod dalam repo ini
(`.github/workflows/release.yml`) dan tidak dibina pada komputer peribadi.
Setiap keluaran perlu diluluskan secara manual (persekitaran `release`)
sebelum ditandatangani dan diterbitkan. Fail yang ditandatangani hanyalah
fail yang dibina daripada repo ini; pustaka pihak ketiga tidak ditandatangani
secara berasingan.

- Penulis (committer) dan penyemak: [rayz1156](https://github.com/rayz1156)
- Pelulus keluaran: [rayz1156](https://github.com/rayz1156)
- Setiap ahli memakai pengesahan dua faktor untuk GitHub.

### Privasi

Program ini tidak memindahkan sebarang maklumat ke sistem rangkaian lain
kecuali semakan kemas kini yang diterangkan dalam **Kemas kini** (satu
permintaan HTTPS ke GitHub tanpa data pengguna), yang boleh dimatikan
dalam Tetapan. Indeks dan tetapan kekal pada komputer anda.

### Ujian hujung ke hujung

`scripts\e2e-vhd.ps1` mencipta VHDX NTFS sementara 512 MB, mengisinya
(5,000 fail, nama Unicode, laluan 300 aksara, pautan keras, fail 50 MB,
gelung junction), dan menguji indeks semula, carian, kejar USN, journal
dipadam dan journal kecil yang berbalut. Jalankan daripada PowerShell
pentadbir:

```powershell
cargo build
.\scripts\e2e-vhd.ps1 -Exe target\debug\cari.exe
```

`scripts\e2e-indexer.ps1` menguji pengindeks dan paip pada VHDX yang sama:
pengindeks pentadbir dalam mod laju, pengindeks kedua keluar dengan 0,
fail baharu, nama baharu dan padam kelihatan dalam masa 1 saat, klien
pengguna biasa (integriti sederhana) mendapat hasil melalui paip, privasi
setiap klien, `cari henti` dalam masa 3 saat dengan indeks disimpan,
indeks yang disimpan oleh `cari indeks-semula` dibawa ke pengindeks tanpa
diimbas semula, dan carian tempatan apabila pengindeks dibunuh. Ia memakai paip dan folder data
sendiri, jadi pengindeks sebenar tidak disentuh:

```powershell
cargo build --profile e2e      # dioptimumkan, tetapi cangkuk ujian masih aktif
.\scripts\e2e-indexer.ps1
```

Binaan release yang dijalankan sebagai pentadbir mengabaikan `CARI_PIPE`,
`CARI_DATA_DIR` dan `CARI_ROOTS`, sebab itu skrip ini memakai binaan debug
atau `e2e`. Setiap semakan mencetak PASS atau FAIL; kod keluar 0 hanya jika
semua lulus, 2 jika bukan pentadbir. VHDX dan folder sementara sentiasa
dipadam. e2e-indexer menulis `settings.toml` dalam folder data sementaranya
dengan `excluded_volumes` berisi setiap volum lain, jadi hanya VHD diindeks
(skrip menyemak bahawa `status` hanya menyenaraikan VHD). Sebelum mula,
kedua-dua skrip menyemak bahawa binaan itu menghormati cangkuk ujian, dan
keluar dengan 2 jika tidak.

**Semua semakan pentadbir sekali gus** (bina, ujian `#[ignore]` yang perlu
pentadbir, kedua-dua skrip VHD, ringkasan LULUS/GAGAL dalam
`target\semak-admin.log`), daripada PowerShell pentadbir:

```powershell
powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
```

Keluar dari Cari (menu dulang) sebelum menjalankan semak-admin: skrip itu
menunggu Enter (atau 10 saat) pada permulaan dan tidak pernah menghentikan
pengindeks sebenar sendiri.

### Semakan manual

Perkara yang perlu dilihat oleh orang (gesaan UAC pada pelancaran pertama,
tetingkap muncul dalam 200 ms selepas kekunci pantas, seret hasil ke folder
Explorer, klik kanan menunjukkan menu Explorer, Delete ke Tong Kitar
Semula, nama CJK dan emoji dipaparkan tanpa kotak kosong, tema gelap/cerah
mengikut Windows, dan lain-lain) disenaraikan dengan langkah dan hasil yang
dijangka dalam [`docs/manual-checklist-pelan-2.md`](docs/manual-checklist-pelan-2.md).
Langkah pemilik untuk keluaran (kunci minisign, repo GitHub, keluaran
pertama) dan semakan mula bersama Windows, kemas kini serta buang ada dalam
[`docs/manual-checklist-pelan-3.md`](docs/manual-checklist-pelan-3.md).

### CI

`.github/workflows/ci.yml` menjalankan `cargo fmt`, clippy, ujian, binaan
release dan `scripts\check-exe.ps1` pada `windows-latest` bagi setiap push
ke `main` dan setiap pull request. `.github/workflows/release.yml` membina,
menyemak dan menandatangani keluaran untuk tag `v*`, kemudian mencipta draf
keluaran yang diterbitkan oleh pemilik selepas disemak.

**Ujian yang dilangkau di CI:** runner `windows-latest` berjalan sebagai
pentadbir, dan Cari yang dinaikkan sengaja mengabaikan cangkuk ujian
`CARI_*` (folder data, folder akar, paip). Oleh itu ujian yang bergantung
pada cangkuk itu melangkau diri apabila proses ujian dinaikkan, dengan
mesej `<nama>: skipped in an elevated process`; ia tetap berjalan dalam
terminal biasa (tidak dinaikkan):

- `crates/cari-cli/tests/cli.rs`: 21 ujian yang memanggil `elevated_skip`
  (laluan carian, pengindeks, `henti`, `status`, `--reindex` dan cadangan).
- `crates/cari-cli/tests/indexer.rs`: 17 ujian yang memanggil
  `elevated_skip` (paip, hello, had sambungan, tetapan, `henti`).
- `crates/cari-cli/tests/ui_backend.rs`: 2 ujian yang memanggil
  `elevated_skip`.
- `crates/cari-ipc/tests/pipe.rs`: `dacl_denies_other_sid` (pelayan yang
  dinaikkan turut membenarkan Administrators).
- `crates/cari-cli/tests/autostart.rs`: `roles_refuse_when_not_elevated`,
  `buang_unelevated_removes_run_entry_only`,
  `buang_unelevated_leaves_no_data_folder_behind`.

Ujian yang dilangkau hanya apabila `GITHUB_ACTIONS=true`, dengan mesej
`skipped on CI: <sebab>` (ia tetap berjalan secara tempatan):

- `crates/cari-cli/tests/ui_smoke.rs`: 8 ujian asap tetingkap, kerana
  runner tiada OpenGL desktop 2.0.
- `crates/cari-shell/src/actions.rs`: `recycle_moves_temp_file_away`,
  kerana Tong Kitar Semula akaun runner tidak menyimpan salinan.

Ujian `#[ignore]` yang perlu pentadbir hanya berjalan melalui
`scripts\semak-admin.ps1`.

### Lesen

MIT; lihat [`LICENSE`](LICENSE). Lesen crate pihak ketiga yang dibina ke
dalam `cari.exe` disertakan dalam setiap keluaran sebagai
`THIRD_PARTY_LICENSES.html` (dijana oleh `cargo about` daripada `about.toml`
dan `about.hbs`). Pemasang `Cari-Setup` dibina dengan
[Inno Setup](https://jrsoftware.org/isinfo.php) daripada
`installer/cari.iss` (`scripts/package.ps1`).

## English

Cari is a fast file search tool for Windows 10 (1809+) and 11. It indexes
every volume: fast mode reads the `$MFT` and follows the USN Journal (needs
administrator rights), slow mode walks the folders. The index is saved to
disk, so later searches only catch up on changes. No telemetry, no runtime
dependencies; the only network access is a once-a-day update check you can
turn off (see **Updates**).

### Download

From [GitHub Releases](https://github.com/rayz1156/cari/releases/latest),
pick one:

- **`Cari-Setup-<version>.exe`** (recommended for most people):
  double-click, no administrator. Cari is installed to
  `%LOCALAPPDATA%\Programs\Cari`, with a Start menu shortcut (and a
  desktop one if ticked), and can be removed from Settings → Apps. It
  updates itself.
- **`Cari-<version>-portable.zip`**: extract the `Cari` folder anywhere you
  can write (a USB drive, for example) and run `cari.exe`. Its
  `cari.portable` file keeps the settings and index in that folder. To
  remove it, delete the folder.
- **`cari.exe`**: the same single exe, with no folder or shortcut.

All three hold the same `cari.exe`.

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
cari stop                             # stop the indexer
```

The Malay names work too: `cari`, `indeks-semula`, `henti`, `--semua`, `--sistem`.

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

### Search window

Double-click `cari.exe` (no arguments) to open the search window. No console
window stays open. The window runs as the normal user; it asks for the
indexer to run as administrator (one UAC prompt on first launch) so every
volume stays in fast mode.

- **Hotkey:** `Ctrl+Alt+Space` shows or hides the window from any app
  (changeable in Settings).
- **Keys in the result list:**

  | Key | Action |
  |---|---|
  | `Enter` | open the file with its default program (at most 16 at once) |
  | `Ctrl+Enter` | open Explorer with the file selected |
  | `Ctrl+C` | copy the files (paste into an Explorer folder) |
  | `Ctrl+Shift+C` | copy the paths as text |
  | `Delete` | send to the Recycle Bin |
  | `↑` `↓` `PgUp` `PgDn` `Home` `End`, `Shift`+arrows | move and select |
  | `Ctrl+A` | select all |
  | `Esc` | hide the window |

  Right-click a result for the real Explorer menu; drag results into an
  Explorer folder or another app. Click a column header to sort.
- **Tray:** a magnifier icon. Left-click shows the window; right-click
  offers Show, Settings and Exit. The X button only hides the window;
  **Exit** closes the window, the tray icon and the indexer.
- **Slow-mode label:** when UAC is refused or the account is not an
  administrator, the window searches by itself in slow mode and shows the
  yellow line "Slow mode: run as administrator for full speed" with a
  **Run as administrator** button. "Indexer disconnected; reconnecting…"
  means the indexer stopped; the window reconnects or falls back to slow
  mode by itself.
- Settings (⚙ or the tray menu): language, hotkey, start with Windows,
  automatic updates, excluded volumes and folders, show system files, show
  all files, and the **Remove Cari from this computer** button. Saved in
  `settings.toml` in the data folder.

### Indexer

`cari.exe --indexer` is the long-lived indexer (the window launches it
through UAC). It owns the pipe `\\.\pipe\cari-<your SID>`, keeps every volume
current (a change shows up in under 1 second in fast mode) and answers the
window and the command line. `cari search`, `status` and `reindex` ask the
indexer first; when it is not running they load the index themselves as
before. The command line never launches the indexer (no UAC).

**Stop the indexer:**

```powershell
cari stop         # or: cari henti
```

The indexer saves its index first, then exits (usually in under 3 seconds
for an index of ordinary size; a very large index, or a running reindex
that must be cancelled first, can take longer, and `cari henti` waits up
to 60 seconds).
Exit codes: `0` stopped, `1` no indexer running, `2` error. The tray menu's
**Exit** does the same. An indexer from another version of Cari is stopped
too (the window then launches the new one).

When the indexer fails at start it exits with code `3` and writes why (a
line `FATAL pid <number>: …`) to `cari-indexer-user.log` in the data folder.
The window that launched it shows that reason. The user can write this
file, so the elevated indexer never reads it.

**Keep `cari.exe` in a folder you cannot write** (for example
`C:\Program Files\Cari\`) for fast mode. The indexer runs elevated, and
Windows loads some DLLs from the exe's folder first: a DLL that an ordinary
program drops beside `cari.exe` (say, in Downloads) would run elevated.
Slow mode (no UAC) is not affected.

The window should not run elevated. When it starts that way it shows a
notice: dragging files out does not work, and files you open run
elevated too. It does not relaunch itself.

### Data folder

Index files are named `index-<volume serial, 8 hex digits>.bin`, in:

1. the folder of `cari.exe` itself, when a file `cari.portable` sits beside
   it (portable mode);
2. otherwise `%LOCALAPPDATA%\Cari\`.

The same folder holds `settings.toml` and the local logs (`cari-ui.log`,
rotated at 1 MB × 3). The elevated indexer keeps its index files and
`cari.log` in the protected `indexer\` subfolder. When the data folder's
volume keeps no ACLs (FAT or exFAT, say a portable copy on a USB stick), a
protected folder cannot exist there, so it goes to
`%LOCALAPPDATA%\Cari\indexer\` instead.

### Start with Windows

Settings → **Start with Windows**. Only members of the Administrators group
can use it; for other accounts it is disabled, with a hint. When you tick
it, one UAC prompt appears (once only), and Cari then:

- copies the running `cari.exe` to `C:\Program Files\Cari\cari.exe`, a
  folder only administrators can write;
- registers a Task Scheduler task `\Cari\<your SID>` that starts
  `"C:\Program Files\Cari\cari.exe" --indexer` elevated when you sign in;
- writes the HKCU Run value `Cari` =
  `"C:\Program Files\Cari\cari.exe" --hidden`, which opens the tray icon
  only, no window.

After that there is no UAC at any sign-in, and the indexer runs in fast
mode. The window also starts the indexer through that task, so no UAC
there either. The Program Files copy uses the data folder
`%LOCALAPPDATA%\Cari` (never portable mode); your current settings are
copied there if none exist yet.

**Turn it off:** untick the same option (one UAC). The task, the Run value
and the `C:\Program Files\Cari` folder are removed. If the exe is in use,
the folder goes when the computer restarts. If another administrator on
the same PC still uses the option, the Program Files copy stays for them.

### Updates

Cari checks for an update 2 minutes after it starts, then at most once
every 24 hours (6 hours after a failed check). Turn it off with Settings →
**Automatic updates**.

- A new version is installed only when its minisign signature (Ed25519) is
  valid for the public key built into `cari.exe` and names that version.
  An older or equal version is never installed.
- The new exe takes the old one's place (the old one becomes
  `cari.old.exe`, deleted at the next start) and runs from the next start.
  The status bar shows one line: "Updated to 1.2.0". No dialog.
- A portable copy updates itself. The Program Files copy is updated by the
  elevated indexer; a window running from there never uses the network.
- When the exe's folder cannot be written, the update is skipped silently
  and the log says `update: skipped (folder not writable)`.
- Your own builds (without `CARI_UPDATE_REPO` at build time) never use the
  network.

**What is sent:** each check is one HTTPS GET to `api.github.com`
(`/repos/<owner>/cari/releases/latest`), with the fixed User-Agent
`cari-update` (no version number), no cookies, no sign-in and no query
string. Only when a newer version exists, two more GETs download
`cari.exe` and `cari.exe.minisig` from the GitHub release page
(`github.com`, which redirects to GitHub's file server, also over HTTPS).
Nothing else is sent. HTTPS only, TLS 1.2 or newer.

### Uninstall

- Installed with `Cari-Setup`: Windows Settings → Apps → **Cari** →
  Uninstall. If start with Windows is on, turn it off in Cari first (the
  uninstaller reminds you).
- Settings → **Remove Cari from this computer** (click twice; one UAC):
  removes start with Windows (the task, the Run value, the Program Files
  copy) and the protected index folder `indexer\`, which a normal user
  cannot delete.
- Or from an administrator terminal: `cari buang` (alias `uninstall`).
  Without administrator rights it removes only the Run value, and exits
  with code `2` while the task or the protected folder remains.
- Then delete the data folder (`%LOCALAPPDATA%\Cari`) yourself, or the
  portable folder with its `cari.exe`.

### Verify a download

Each release on GitHub Releases has `cari.exe`,
`Cari-Setup-<version>.exe`, `Cari-<version>-portable.zip` (each with a
`.minisig` file), `SHA256SUMS.txt` and `THIRD_PARTY_LICENSES.html`. The
installer's and the zip's signatures name the file
(`Trusted comment: cari <version> <file name>`). Verify `cari.exe` with
minisign (`winget install jedisct1.minisign`), from the download folder:

```powershell
minisign -Vm cari.exe -P <key from keys/minisign.pub>
```

`<key from keys/minisign.pub>` is that file's second line (it starts with
`RW`). Expected: `Signature and comment signature verified` and
`Trusted comment: cari <version> x86_64-pc-windows-gnu`.

### SmartScreen

Early releases are not signed with a code-signing certificate, so Windows
SmartScreen may show "Windows protected your PC" the first time `cari.exe`
runs. Verify the download first (above), then click **More info** →
**Run anyway**. An application for free open source code signing is in
progress (see **Code signing policy**).

### Code signing policy

Windows releases are built by GitHub Actions from the source in this
repository (`.github/workflows/release.yml`), never on a personal computer.
Every release needs manual approval (the `release` environment) before it
is signed and published. Only files built from this repository are signed;
third-party libraries are not signed separately.

- Committers and reviewers: [rayz1156](https://github.com/rayz1156)
- Approvers: [rayz1156](https://github.com/rayz1156)
- Every team member uses two-factor authentication on GitHub.

### Privacy

This program will not transfer any information to other networked systems
unless specifically requested by the user, except for the update check
described in **Updates** (one HTTPS request to GitHub carrying no user
data), which can be turned off in Settings. The index and settings stay on
your computer.

### End-to-end test

`scripts\e2e-vhd.ps1` creates a temporary 512 MB NTFS VHDX, fills it (5,000
files, a Unicode name, a 300-character path, a hard link, a 50 MB file, a
junction loop) and tests reindexing, search, USN catch-up, a deleted journal
and a small journal that wraps. Run it from an elevated PowerShell:

```powershell
cargo build
.\scripts\e2e-vhd.ps1 -Exe target\debug\cari.exe
```

`scripts\e2e-indexer.ps1` tests the indexer and the pipe on the same kind
of VHDX: the elevated indexer in fast mode, a second indexer exiting 0, a
new file, a rename and a delete seen within 1 second, a basic-user client
(medium integrity) getting results through the pipe, privacy per client,
`cari henti` within 3 seconds with the index saved, the index saved by
`cari reindex` carried into the indexer without a rescan, and local search
once the indexer is killed. It uses a pipe and data folder of its own, so the
real indexer is never touched:

```powershell
cargo build --profile e2e      # optimised, but the test hooks still work
.\scripts\e2e-indexer.ps1
```

A release build run as administrator ignores `CARI_PIPE`, `CARI_DATA_DIR`
and `CARI_ROOTS`, which is why these scripts use a debug or `e2e` build.
Every check prints PASS or FAIL; the exit code is 0 only when all pass, 2
when not elevated. The VHDX and the temporary folders are always removed.
e2e-indexer writes a `settings.toml` in its temporary data folder with
every other volume in `excluded_volumes`, so only the VHD is indexed (the
script checks that `status` lists the VHD alone). Before starting, both
scripts check that the build honours the test hooks, and exit 2 if not.

**Every elevated check at once** (build, the `#[ignore]` tests that need
administrator rights, both VHD scripts, a PASS/FAIL summary in
`target\semak-admin.log`), from an elevated PowerShell:

```powershell
powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
```

Exit Cari (tray menu) before running semak-admin: the script waits for
Enter (or 10 seconds) at the start and never stops the real indexer itself.

### Manual checks

What a person has to look at (the UAC prompt on first launch, the window
appearing within 200 ms of the hotkey, dragging a result into an Explorer
folder, right-click showing the Explorer menu, Delete sending to the
Recycle Bin, CJK and emoji names rendering without empty boxes, dark/light
following Windows, and more) is listed with steps and expected results in
[`docs/manual-checklist-pelan-2.md`](docs/manual-checklist-pelan-2.md)
(Malay). The owner's release steps (minisign key, GitHub repository, first
release) and the checks for start with Windows, updates and uninstall are
in [`docs/manual-checklist-pelan-3.md`](docs/manual-checklist-pelan-3.md)
(Malay).

### CI

`.github/workflows/ci.yml` runs `cargo fmt`, clippy, the tests, the release
build and `scripts\check-exe.ps1` on `windows-latest` for every push to
`main` and every pull request. `.github/workflows/release.yml` builds,
checks and signs a release for a `v*` tag, then creates a draft release that
the owner publishes after checking it.

**Tests skipped on CI:** none so far. CI has never run (the repository is
not on GitHub yet), so no test has been seen to fail on the runner. A test
that cannot work on the runner (say, no desktop OpenGL for the window smoke
test, or no interactive clipboard) will be skipped only when
`GITHUB_ACTIONS=true`, printing `skipped on CI: <reason>`, and listed here;
it still runs locally. The `windows-latest` runner is elevated: three tests
in `crates/cari-cli/tests/autostart.rs` (`roles_refuse_when_not_elevated`,
`buang_unelevated_removes_run_entry_only`,
`buang_unelevated_leaves_no_data_folder_behind`) skip themselves when
elevated, and the `#[ignore]` tests that need administrator rights run only
through `scripts\semak-admin.ps1`.

### Licence

MIT; see [`LICENSE`](LICENSE). The licences of the third-party crates built
into `cari.exe` ship with each release as `THIRD_PARTY_LICENSES.html`
(generated by `cargo about` from `about.toml` and `about.hbs`). The
`Cari-Setup` installer is built with
[Inno Setup](https://jrsoftware.org/isinfo.php) from `installer/cari.iss`
(`scripts/package.ps1`).
