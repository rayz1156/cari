# Cari: alat carian fail Windows (MFT + USN Journal)

Tarikh: 24 Dis 2026 · Pemilik: Dr Hariz · Status: draf reka bentuk, menunggu kelulusan

> "Cari" ialah nama kerja (panggilan saya). Nama akhir ditentukan oleh Boss.

## 1. Niat dan sebab

Boss menggunakan UltraSearch (JAM Software 4.8.2). Ia laju, tetapi **kerap meminta kemas kini yang perlu dimuat turun dan dipasang semula**. Kitaran penjagaan itulah masalahnya, bukan kelajuan.

Kami mahu alat carian nama fail yang sekurang-kurangnya selaju UltraSearch, **dipasang sekali dan terus berfungsi tanpa dijaga**. Ia juga akan **diedarkan percuma kepada orang awam** sebagai perisian portable.

Analisis REA ke atas UltraSearch (bukti `ev_0bde08ec…`, `ev_e86d7124…`) menunjukkan ia laju kerana membaca MFT NTFS terus (`JAM.WinApi.NTFS.MFT`) dan mengikut USN Change Journal (`Jam.WinApi.NTFS.ChangeJournal`). Berat 73 MB-nya datang daripada ciri tambahan: eksport Excel/PDF, SharePoint, Google Drive, Azure dan sistem lesen. Kami guna teknik yang sama, tanpa muatan itu.

## 2. Matlamat

1. Carian nama dan laluan fail pada semua volum NTFS, dengan hasil muncul sewaktu menaip: **< 50 ms** untuk 2 juta entri pada laptop biasa.
2. **Satu fail `cari.exe` portable**, ≤ 10 MB, tanpa pemasang dan tanpa kebergantungan (tiada .NET, tiada WebView2, tiada VC++ redistributable).
3. **Tiada penjagaan:** indeks disimpan ke cakera dan dikejar melalui USN pada permulaan; kemas kini senyap dan automatik; pulih sendiri bila journal ditetapkan semula.
4. **Dwibahasa BM/English**, ikut bahasa Windows dan boleh ditukar dalam tetapan.
5. **CLI** untuk skrip dan ejen AI (Claude, OpenBot): `cari.exe cari "laporan ext:docx" --json`.
6. Berfungsi juga **tanpa hak pentadbir** dan pada **volum bukan NTFS** (pendrive exFAT/FAT32), dalam mod sandaran yang lebih perlahan.

## 3. Bukan matlamat (versi 1)

- Carian dalam isi fail
- Cakera rangkaian, awan, SharePoint
- Eksport ke Excel/PDF
- Pratonton fail
- Mac, Android: fasa kemudian (lihat §10)
- iOS: **tidak boleh dibina**, kerana Apple tidak benarkan aplikasi membaca semua fail telefon

## 4. Anti-matlamat (gagal walaupun ia berfungsi)

- Ia memaparkan notis, iklan, permintaan derma, atau peringatan kemas kini yang perlu diklik.
- Pertanyaan UAC muncul setiap kali Windows dihidupkan.
- Ia berhenti secara senyap dan hasil carian jadi lapuk tanpa pengguna sedar.
- Ia memerlukan pemasang, atau memasang semula diri.
- Ia menghantar apa-apa data pengguna keluar (telemetri, nama fail, akaun).

## 5. Kekangan

- **Hak pentadbir:** membuka `\\.\C:` untuk membaca MFT dan USN memerlukan proses yang dinaikkan (elevated).
- **Seret-lepas:** jika tetingkap antara muka berjalan sebagai pentadbir, Windows (UIPI) menyekat seret fail ke aplikasi biasa. Oleh itu antara muka **mesti** berjalan sebagai pengguna biasa.
- **Tandatangan kod:** tiada tandatangan pada keluaran awal. Pengguna akan nampak amaran SmartScreen. Rancangan: Azure Trusted Signing (~USD 10/bulan) bila pengguna ramai. Reka bentuk tidak bergantung padanya.
- **Pengedaran:** sumber terbuka di GitHub, dengan binari di GitHub Releases.
- **Toolchain:** Rust (cargo 1.100 sudah ada di laptop Boss). Sasaran `x86_64-pc-windows-msvc`, CRT dipaut statik. ARM64 Windows boleh ditambah kemudian.
- **OS disokong:** Windows 10 1809 ke atas, dan Windows 11.

## 6. Pendekatan yang dipertimbangkan

| | Pendekatan | Timbal balik | Keputusan |
|---|---|---|---|
| A | **Rust + egui** (antara muka dilukis sendiri) | Satu exe kecil, tiada kebergantungan, muncul serta-merta, lancar dengan jutaan baris. Rupa kurang "Windows asli". | **Dipilih oleh Boss** |
| B | Rust + Tauri (WebView2) | Rupa paling moden, tetapi bergantung pada WebView2 (tiada pada sesetengah Windows 10) dan lambat 200–400 ms untuk muncul. | Ditolak |
| C | C#/.NET | Perlu pengguna memasang .NET Runtime (kitaran kemas kini yang mahu dielak) atau fail 70–150 MB. | Ditolak |
| D | Python/Node | Terlalu berat dan perlahan untuk jutaan fail. | Ditolak |

egui juga berjalan di macOS, jadi pilihan A menyokong fasa Mac.

## 7. Reka bentuk

### 7.1 Struktur proses: satu exe, dua peranan

```
cari.exe            → antara muka + ikon dulang (pengguna biasa)
cari.exe --indexer  → pengindeks (pentadbir), dilancar oleh antara muka
cari.exe cari ...   → CLI, bercakap dengan pengindeks dan cetak hasil
```

- Antara muka melancarkan pengindeks dengan `ShellExecuteExW` verb `runas`. Ada satu pertanyaan UAC pada pelancaran manual.
- **Mula bersama Windows** (pilihan, mati secara lalai): daftar tugas Task Scheduler "Cari" yang berjalan semasa log masuk dengan "Run with highest privileges" (untuk pengindeks), serta entri `HKCU\...\Run` untuk antara muka. Dengan itu tiada UAC setiap kali komputer dihidupkan. Ketika mendaftar, ada satu UAC.
- **Komunikasi:** named pipe `\\.\pipe\cari-<SID pengguna>`. ACL-nya hanya membenarkan SID pengguna yang melancarkan. Mesej berbingkai panjang, dikodkan dengan `bincode`/`postcard`.
- Kalau pengguna menolak UAC atau bukan pentadbir, antara muka menjalankan pengindeks **dalam proses sendiri** dalam mod sandaran (§7.3).

### 7.2 Pengindeksan NTFS (mod laju)

**Imbasan pertama:** baca `$MFT` mentah.
1. `FSCTL_GET_NTFS_VOLUME_DATA` memberi saiz rekod dan lokasi MFT. Baca run list `$MFT` daripada rekod 0.
2. Baca MFT secara berurutan dalam blok besar (contohnya 4–16 MB), kemudian hurai setiap rekod FILE. Gunakan pembetulan fixup/update sequence. Dari setiap rekod, ambil:
   - `$STANDARD_INFORMATION`: masa cipta, ubah, akses, dan atribut
   - `$FILE_NAME`: nama dan FRN induk. Utamakan namespace Win32 atau Win32&DOS; abaikan nama DOS 8.3 sahaja.
   - `$DATA` tanpa nama: saiz logik
   - `$ATTRIBUTE_LIST` bila ada: susul rekod sambungan untuk nama dan saiz
3. Buang rekod yang tidak digunakan. Fail sistem `$...` di akar disembunyikan secara lalai.
4. **Sandaran:** jika penghuraian mentah gagal (contohnya MFT rosak atau format luar jangka), guna `FSCTL_ENUM_USN_DATA`. Ia memberi nama dan FRN induk sahaja; saiz dan tarikh diisi kemudian di latar dengan `GetFileInformationByHandleEx` secara malas.

Sasaran: 1 juta rekod dalam < 5 s pada SSD.

**Mengikut perubahan:** USN Change Journal.
- `FSCTL_QUERY_USN_JOURNAL`. Jika journal tiada, cipta dengan `FSCTL_CREATE_USN_JOURNAL` (saiz lalai Windows; panggilan saya, kerana Windows sendiri biasanya sudah mengaktifkannya pada C:).
- Satu thread bagi setiap volum menjalankan `FSCTL_READ_USN_JOURNAL` dengan `BytesToWaitFor` supaya ia menyekat sehingga ada perubahan. Sebab yang dikendalikan: create, delete, rename old/new, data extend/overwrite/truncate (kemas kini saiz dan masa), basic info change.
- **Pulih sendiri:** jika `UsnJournalID` berubah, atau USN tersimpan < `FirstUsn` (journal terpotong), atau ralat `ERROR_JOURNAL_DELETE_IN_PROGRESS`/`ERROR_JOURNAL_NOT_ACTIVE`, imbas semula MFT secara senyap. Indeks lama kekal boleh dicari sehingga imbasan baharu siap.
- **Volum:** enumerasi dengan `FindFirstVolumeW`, termasuk volum berhuruf dan yang dilekap pada folder. Kesan pemasangan atau penanggalan USB melalui `WM_DEVICECHANGE` (antara muka) atau `CM_Register_Notification` (pengindeks).

### 7.3 Mod sandaran (tanpa pentadbir / bukan NTFS)

- Imbas dengan `FindFirstFileExW(FindExInfoBasic, FIND_FIRST_EX_LARGE_FETCH)` secara selari (rayon, satu tugas bagi setiap direktori).
- Ikut perubahan dengan `ReadDirectoryChangesW` pada akar setiap volum (rekursif). Jika penimbal limpah, imbas semula subpokok yang terjejas.
- Antara muka memaparkan label kecil "Mod perlahan: jalankan sebagai pentadbir untuk kelajuan penuh", dengan satu butang. Label itu tidak muncul sebagai pop-up.

### 7.4 Indeks

- **Dalam memori, bagi setiap volum:**
  - arena nama UTF-8, dengan salinan versi huruf kecil yang dilipat untuk perbandingan pantas
  - tatasusunan rekod padat: indeks induk, ofset nama, saiz, mtime, ctime, atribut, FRN
  - peta FRN → indeks
  - laluan penuh dibina secara malas dengan menyusuri induk, dan dicache untuk hasil yang dipaparkan
  - sasaran ≤ 120 MB bagi setiap 1 juta entri
- **Carian:** imbasan linear selari (rayon) ke atas arena huruf kecil, dengan pra-penapis memchr/SIMD untuk subrentetan. Hasil distrim ke antara muka secara bertahap. Pertanyaan baharu membatalkan pertanyaan lama.
- **Simpan ke cakera:** `%LOCALAPPDATA%\Cari\index-<nombor siri volum>.bin`. Kandungannya: versi format, `UsnJournalID`, USN terakhir, dan data indeks yang dimampatkan (zstd). Disimpan setiap 10 minit kalau ada perubahan, dan semasa keluar. Ditulis secara atomik (fail sementara, kemudian `MoveFileExW REPLACE_EXISTING`). Semasa mula, muatkan dan kejar USN; sasaran < 1 s.
- **Mod portable penuh:** jika fail `cari.portable` wujud di sebelah `cari.exe`, semua data dan tetapan disimpan di folder itu.

### 7.5 Bahasa carian

| Sintaks | Maksud |
|---|---|
| `laporan lnpt` | semua perkataan wujud dalam nama (AND), tidak peka huruf |
| `a \| b` | atau |
| `!temp` | bukan |
| `"laporan akhir"` | frasa tepat |
| `*.pdf`, `lap?ran` | wildcard |
| `/^IMG_\d+\.jpg$/` | regex (crate `regex`) |
| `ext:pdf;docx` | sambungan fail |
| `size:>100mb`, `saiz:<1kb` | saiz |
| `modified:today`, `ubah:minggu-ini`, `dm:2026-12` | tarikh ubah |
| `created:` / `cipta:` | tarikh cipta |
| `path:Downloads` | padan dengan laluan penuh, bukan nama sahaja |
| `folder:` / `file:` | jenis entri |

- Kata kunci ada versi BM dan English.
- Jika tiada hasil, cadangkan padanan **fuzzy** (jarak edit ≤ 2) di bawah "Mungkin maksud anda…".

### 7.6 Antara muka (egui + eframe, renderer glow/wgpu)

```
┌──────────────────────────────────────────────────────────┐
│ 🔍 laporan ext:docx                               ⚙  ✕  │
├──────────────────────────────────────────────────────────┤
│ Nama                  Laluan                Saiz  Diubah │
│ Laporan LNPT.docx     C:\Users\...\Docs    48 KB  2 hari │
│ laporan akhir v3.docx D:\Kerja\UPSI       120 KB  12 Dis │
│ ...                                                      │
├──────────────────────────────────────────────────────────┤
│ 2,341 hasil · 2.1 juta fail diindeks · 12 ms             │
└──────────────────────────────────────────────────────────┘
```

- **Hotkey global** (lalai `Ctrl+Alt+Space`, boleh ditukar) melalui `RegisterHotKey`; ia menunjuk atau menyembunyikan tetingkap. `Esc` menyembunyikan. Ikon di dulang sistem.
- Senarai maya. Klik tajuk lajur untuk susun. Lajur: Nama, Laluan, Saiz, Diubah; Dicipta pilihan.
- **Papan kekunci:**
  - `Enter`: buka
  - `Ctrl+Enter`: buka folder dan pilih fail (`SHOpenFolderAndSelectItems`)
  - `Ctrl+C`: salin fail
  - `Ctrl+Shift+C`: salin laluan
  - `Delete`: ke Recycle Bin (`IFileOperation`)
- **Klik kanan:** menu konteks Explorer sebenar (`IContextMenu` melalui `SHCreateDefaultContextMenu`), dipaparkan sebagai menu Win32.
- **Seret keluar:** OLE `DoDragDrop` dengan `CF_HDROP` daripada baris yang dipilih. Perlu jambatan Win32 kecil kerana egui tidak menyediakannya.
- Ikon fail daripada `SHGetFileInfo` (dicache mengikut sambungan).
- Tema gelap/terang ikut Windows. Fon Segoe UI. Skala DPI per-monitor.

### 7.7 CLI

```
cari.exe cari "<pertanyaan>" [--limit N] [--json] [--sort name|size|modified]
cari.exe status            # volum, bilangan entri, mod, versi
cari.exe indeks-semula     # paksa imbasan semula
```

- Jika pengindeks tidak berjalan, CLI cuba melancarkannya; jika gagal, ia menjalankan mod sandaran sementara.
- Kod keluar: 0 ada hasil, 1 tiada hasil, 2 ralat.
- Output `--json` ialah satu objek bagi setiap baris (NDJSON): `path`, `name`, `size`, `modified`, `created`, `is_dir`.
- Alias English: `search`, `status`, `reindex`.

### 7.8 Kemas kini senyap

- Sekali sehari, dan hanya jika dibenarkan dalam tetapan (aktif secara lalai), semak `https://api.github.com/repos/<pemilik>/cari/releases/latest`.
- Jika ada versi lebih baharu:
  1. Muat turun `cari.exe` dan `cari.exe.minisig` ke folder sementara.
  2. **Sahkan tandatangan ed25519 (minisign)** dengan kunci awam yang terbenam dalam binari. Kalau gagal, buang sahaja. Ini mencegah kemas kini palsu jika akaun atau pautan dirampas.
  3. Semasa aplikasi ditutup atau mula semula: namakan semula `cari.exe` kepada `cari.old.exe`, letak exe baharu, dan padam `.old` pada pelancaran seterusnya. Windows membenarkan exe yang sedang berjalan dinamakan semula.
- Tiada dialog. Satu baris di bar status: "Dikemas kini ke 1.2.0".
- Jika folder exe tidak boleh ditulis (contohnya Program Files tanpa hak), langkau kemas kini secara senyap dan catat dalam log.

### 7.9 Tetapan dan log

- Tetapan disimpan dalam `%LOCALAPPDATA%\Cari\settings.toml` (atau di sebelah exe dalam mod portable). Pilihannya:
  - bahasa
  - hotkey
  - mula bersama Windows
  - kemas kini automatik
  - volum yang dikecualikan
  - folder yang dikecualikan (contohnya `C:\Windows\WinSxS`)
  - papar fail tersembunyi/sistem
- Log berputar `cari.log` (maksimum 1 MB × 3), setempat sahaja.
- **Buang:** pilihan "Buang dari permulaan Windows" memadam tugas Task Scheduler dan entri Run. Selepas itu pengguna padam folder.

### 7.10 Privasi pada PC dikongsi (keputusan Boss)

- **Secara lalai, hasil disembunyikan** jika laluannya berada di bawah folder profil akaun lain (`C:\Users\<bukan akaun yang mencari>\`, ditentukan melalui `ProfileList` dalam registry) atau dalam folder sistem dilindungi (`System Volume Information`, `$Recycle.Bin\<SID lain>`, `C:\Windows\CSC`).
- Penapisan berlaku dalam pengindeks, bagi setiap sambungan pipe, mengikut SID klien. SID itu diambil dengan `GetNamedPipeClientProcessId` dan token proses, bukan dipercayai daripada mesej. Subpokok yang dikecualikan ditanda sekali dalam indeks sebagai bitset, supaya penapisan tidak melambatkan carian.
- Tetapan "Papar semua fail" mematikan penapisan untuk pengguna itu.
- Penyemakan ACL bagi setiap fail **tidak** dibuat dalam versi 1.

### 7.11 Keputusan tambahan (panggilan saya, untuk semakan Boss)

1. **Keselamatan "mula bersama Windows":** bila diaktifkan, pengindeks disalin ke `C:\Program Files\Cari\cari.exe` (folder yang hanya boleh ditulis pentadbir). Tugas Task Scheduler menunjuk ke salinan itu. Pengindeks sendiri mengemas kini salinan itu selepas mengesahkan tandatangan minisign. Mematikan pilihan ini memadam tugas dan folder tersebut.
2. **Akaun bukan pentadbir** (termasuk yang menaip kata laluan pentadbir di UAC): mod perlahan dalam versi 1. Mod laju hanya untuk akaun dalam kumpulan Administrators.
3. **Kitaran hayat pengindeks:** ia terus berjalan di latar (ikon dulang kekal) selepas tetingkap ditutup, dan berhenti melalui menu dulang "Keluar". CLI tidak akan mencetuskan UAC. Jika pengindeks tidak berjalan, CLI membaca `index-*.bin` terus secara baca-sahaja dan menandakan `"stale": true` dalam output.
4. **Mod perlahan:** semasa dilancarkan, indeks tersimpan dipaparkan serta-merta (ditanda "mungkin lapuk"), dan imbasan semula penuh dibuat di latar. Sasaran "< 1 s" dalam §8 hanya terpakai untuk mod laju.
5. **Hard link:** satu entri bagi setiap laluan (setiap `$FILE_NAME` Win32), bukan bagi setiap FRN. Peta FRN memetakan kepada senarai entri.

### 7.12 Lesen dan pengedaran

- Kod sumber terbuka dengan lesen MIT (panggilan saya). Repo GitHub di bawah akaun Boss.
- Binari di GitHub Releases. Binaan dibuat oleh GitHub Actions (`windows-latest`) supaya boleh disemak orang awam. Tandatangan minisign dibuat dengan kunci peribadi Boss, yang disimpan sebagai rahsia Actions.

## 8. Ukuran kejayaan

| Ukuran | Sasaran |
|---|---|
| Imbasan pertama, C: dengan ~1–2 juta fail (SSD) | < 10 s |
| Mula semula dengan indeks tersimpan, termasuk kejar USN | < 1 s |
| Masa pertanyaan subrentetan, 2 juta entri | < 50 ms |
| Memori | ≤ 120 MB bagi setiap juta entri |
| Saiz `cari.exe` | ≤ 10 MB |
| Perubahan fail kelihatan dalam hasil | < 1 s |
| Pertanyaan UAC selepas "mula bersama Windows" diaktifkan | 0 setiap kali log masuk |

## 9. Diserahkan kepada pembina

- Struktur crate dan modul. Cadangan: workspace dengan `cari-core` (indeks, pertanyaan), `cari-ntfs` (MFT/USN), `cari-fallback`, `cari-ui`, `cari-cli` dan `cari-win` (jambatan Win32).
- Pilihan crate (`windows`, `eframe`, `rayon`, `regex`, `memchr`, `zstd`, `minisign-verify`, `postcard`, `serde`).
- Format binari indeks, protokol pipe, dan algoritma fuzzy.
- Strategi ujian. Penghurai MFT mesti diuji dengan imej VHD kecil yang dicipta dalam ujian, termasuk kes `$ATTRIBUTE_LIST`, fail sparse, hard link (beberapa `$FILE_NAME`) dan nama Unicode.
- Reka ikon. Nama akhir ditentukan oleh Boss.

## 10. Fasa kemudian (bukan skop dokumen ini)

- **Fasa 2, macOS:** `getattrlistbulk`/`searchfs` untuk imbasan, FSEvents untuk perubahan; antara muka egui yang sama. Perlu notarisasi Apple (USD 99/tahun), kebenaran Full Disk Access dan Accessibility, dan Mac sebenar atau runner macOS GitHub Actions untuk membina dan menguji.
- **Fasa 3, Android:** cari fail dalam telefon. Aplikasi Kotlin berasingan yang menggunakan semula `cari-core` melalui JNI. Perlu kebenaran "All files access" (`MANAGE_EXTERNAL_STORAGE`) dan kelulusan polisi Google Play.
- **iOS:** tidak boleh, kerana sandbox Apple.
- Kemudian: tandatangan kod Azure Trusted Signing, carian dalam isi fail, dan sokongan ARM64.
