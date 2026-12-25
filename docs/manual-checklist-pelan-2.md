# Senarai semak manual Cari, Pelan 2

Semakan ini perlu dibuat oleh orang, kerana ia melibatkan klik, mata dan
gesaan UAC yang ujian automatik tidak dapat lakukan. Buat semuanya sekali
selepas Pelan 2 siap. Tandakan `[x]` pada setiap perkara yang lulus. Jika
ada yang gagal, catat nombornya dan apa yang berlaku.

## Sebelum mula

1. **Keluar dari Cari (menu dulang) sebelum menjalankan semak-admin**: klik
   kanan ikon Cari dalam dulang, pilih **Keluar**. Skrip itu mengingatkan
   perkara ini pada permulaan dan menunggu Enter (atau 10 saat); ia tidak
   pernah menghentikan Cari sendiri.

   Kemudian jalankan semakan admin automatik (sekali sahaja). Buka PowerShell
   sebagai pentadbir: klik kanan **Windows PowerShell**, pilih
   **Run as administrator**. Tampal baris ini, kemudian tekan Enter:

   ```
   powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
   ```

   Tunggu sehingga **RINGKASAN** muncul (20 hingga 40 minit). Jangkaan:
   "SEMUA LULUS". Jika ada GAGAL, hantar fail
   `C:\Users\Hariz\Projects\cari\target\semak-admin.log`.
2. Program yang diuji: `C:\Users\Hariz\Projects\cari\target\release\cari.exe`
   (dibina oleh langkah 1). Dalam senarai ini ia disebut "cari.exe". Dalam
   PowerShell, taip arahan penuh dengan `&` di hadapan, contohnya
   `& C:\Users\Hariz\Projects\cari\target\release\cari.exe status`.
3. Kekunci pantas lalai: **Ctrl+Alt+Space**.
4. **Lajur "Elevated" dalam Task Manager** (dipakai dalam A1, H1 dan H3):
   buka Task Manager (Ctrl+Shift+Esc), pergi ke tab **Details**, klik kanan
   pada tajuk mana-mana lajur (contoh "Name"), pilih **Select columns**,
   tandakan **Elevated**, kemudian tekan **OK**. Lajur itu menunjukkan Yes
   bagi proses pentadbir dan No bagi yang lain.

## A. Pelancaran pertama dan UAC

- [ ] **A1. Gesaan UAC sekali sahaja (akaun pentadbir).** Pastikan tiada
  Cari sedang berjalan (Task Manager: tiada `cari.exe`). Klik dua kali
  cari.exe dalam Explorer.
  *Jangkaan:* satu gesaan UAC muncul. Tekan **Yes**. Tetingkap carian
  terbuka, tiada tetingkap konsol hitam (walaupun sekejap), dan selepas
  beberapa saat tiada baris kuning. Task Manager (tab Details, lajur
  "Elevated") menunjukkan `cari.exe` dengan Elevated = Yes (pengindeks) dan
  satu lagi dengan Elevated = No (tetingkap).
- [ ] **A2. Tolak UAC.** Keluar dari Cari (menu dulang, **Keluar**). Klik dua
  kali cari.exe sekali lagi dan tekan **No** pada UAC.
  *Jangkaan:* tetingkap tetap terbuka dan mencari. Baris kuning "Mod
  perlahan: jalankan sebagai pentadbir untuk kelajuan penuh" muncul dengan
  butang **Jalankan sebagai pentadbir**.
- [ ] **A3. Butang Jalankan sebagai pentadbir.** Pada tetingkap A2, klik
  butang itu.
  *Jangkaan:* UAC muncul di hadapan tetingkap. Tekan **Yes**: tiada konsol
  muncul, baris kuning hilang, hasil kini datang daripada pengindeks.
- [ ] **A4. Akaun pengguna biasa (jika ada akaun bukan pentadbir).** Log
  masuk sebagai pengguna biasa dan buka cari.exe.
  *Jangkaan:* tiada UAC; tetingkap terus dalam mod perlahan dengan baris
  kuning.
- [ ] **A5. Ujian UAC daripada pembangun (pilihan).** Dalam PowerShell biasa
  (bukan pentadbir), dalam folder `C:\Users\Hariz\Projects\cari`:
  `cargo test -p cari-shell -- --ignored launch_indexer_elevated_asks_uac`.
  Tekan **No**: ujian mencetak `Refused`. Jalankan sekali lagi dan tekan
  **Yes**: ujian mencetak `Started` (tamatkan proses ujian itu selepasnya
  dalam Task Manager).

## B. Tetingkap dan konsol

- [ ] **B1. Tiada konsol pada klik dua kali.** Klik dua kali cari.exe.
  *Jangkaan:* hanya tetingkap carian; tiada tetingkap konsol hitam yang
  kekal.
- [ ] **B2. Konsol kekal dari terminal.** Dalam PowerShell, jalankan
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe status`.
  *Jangkaan:* baris status dicetak dalam terminal yang sama; terminal tidak
  tertutup.
- [ ] **B3. Pelancaran kedua.** Dengan Cari tersembunyi dalam dulang, klik
  dua kali cari.exe sekali lagi.
  *Jangkaan:* tetingkap yang sedia ada muncul di hadapan; tiada tetingkap
  atau ikon dulang kedua.

## C. Kekunci pantas (sasaran 200 ms)

- [ ] **C1. Muncul serta-merta.** Tekan **Esc** untuk menyembunyikan
  tetingkap. Tekan **Ctrl+Alt+Space**.
  *Jangkaan:* tetingkap muncul di hadapan serta-merta (terasa segera,
  bawah 200 ms), kursor dalam kotak carian dan anda boleh terus menaip.
- [ ] **C2. Sembunyi.** Tekan Ctrl+Alt+Space sekali lagi semasa tetingkap
  di hadapan.
  *Jangkaan:* tetingkap tersembunyi.
- [ ] **C3. Dari aplikasi lain.** Klik aplikasi lain (contoh Notepad),
  kemudian tekan Ctrl+Alt+Space.
  *Jangkaan:* Cari datang ke hadapan (bukan tersembunyi).
- [ ] **C4. Tukar kekunci.** Dalam Tetapan, tetapkan kekunci pantas kepada
  `Ctrl+Shift+F12` dan tekan **Simpan**.
  *Jangkaan:* Ctrl+Shift+F12 terus berfungsi; Ctrl+Alt+Space tidak lagi.
  Kemudian cuba `Ctrl+Foo`: mesej "Kekunci pantas tidak sah" muncul dan
  tiada yang disimpan. Cuba kekunci yang sudah dipakai program lain:
  mesej "Kekunci pantas … sudah digunakan oleh program lain" muncul.
  Kembalikan kepada `Ctrl+Alt+Space` selepas itu.

## D. Dulang sistem (tray)

- [ ] **D1. Butang X.** Klik X pada tetingkap.
  *Jangkaan:* tetingkap tersembunyi, ikon kanta pembesar kekal dalam
  dulang, `cari.exe` masih dalam Task Manager.
- [ ] **D2. Klik kiri ikon.** *Jangkaan:* tetingkap muncul di hadapan.
- [ ] **D3. Klik kanan ikon.** *Jangkaan:* menu **Tunjuk** (tebal),
  **Tetapan**, **Keluar**. Esc atau klik di tempat lain menutup menu.
  **Tetapan** membuka tetingkap pada paparan tetapan.
- [ ] **D4. Keluar.** Pilih **Keluar**.
  *Jangkaan:* ikon hilang dari dulang serta-merta (tiada ikon hantu bila
  tetikus lalu), kedua-dua `cari.exe` (tetingkap dan pengindeks) hilang
  dari Task Manager, dan Ctrl+Alt+Space bebas semula.
- [ ] **D5. Explorer dimulakan semula.** Dengan Cari dalam dulang, buka Task
  Manager, klik kanan **Windows Explorer**, pilih **Restart**.
  *Jangkaan:* ikon Cari muncul semula dalam dulang.
- [ ] **D6. Bahasa menu.** Dalam Tetapan, tukar bahasa kepada English dan
  Simpan.
  *Jangkaan:* label tetingkap bertukar; menu dulang kini Show, Settings,
  Exit. Kembalikan kepada Bahasa Melayu.
- [ ] **D7. Ujian dulang daripada pembangun (pilihan).** Dalam PowerShell
  biasa, dalam folder projek:
  `cargo test -p cari-shell -- --ignored --nocapture tray_by_hand`. Dalam
  60 saat: tekan Ctrl+Alt+Shift+K, klik kiri ikon ujian, klik kanan dan
  pilih Settings, kemudian Exit.
  *Jangkaan:* ujian lulus (`ok`).

## E. Carian dan senarai hasil

- [ ] **E1. Carian asas.** Taip sebahagian nama fail yang anda tahu ada.
  *Jangkaan:* hasil muncul semasa menaip; klik tajuk lajur menyusun (klik
  lagi untuk menurun); tatal ke bawah memuatkan lebih banyak hasil.
- [ ] **E2. Perubahan langsung.** Dengan Cari terbuka (mod laju), cipta fail
  baharu di Desktop bernama `ujian-langsung.txt`, kemudian taip
  `ujian-langsung` dalam Cari.
  *Jangkaan:* fail itu muncul dalam masa kira-kira 1 saat. Padam fail itu:
  ia hilang dari hasil dalam masa kira-kira 1 saat.
- [ ] **E3. Nama CJK dan emoji.** Cipta fail di Desktop bernama
  `日本語 テスト 😀.txt` (salin nama ini), kemudian cari `テスト`.
  *Jangkaan:* nama dipaparkan dengan betul: aksara Jepun dan emoji, tiada
  kotak kosong (tofu). Padam fail itu selepas semakan.
- [ ] **E4. Ikon.** *Jangkaan:* lajur Nama menunjukkan ikon sebenar (folder,
  .docx, .pdf, .exe) yang tajam pada skala paparan 125 % dan 150 %
  (Settings, Display, Scale). Menatal senarai panjang terasa lancar.
- [ ] **E5. Masa fon selepas but semula.** Selepas komputer dihidupkan
  semula, buka Cari dan cari nama yang mengandungi aksara Cina.
  *Jangkaan:* teks muncul dalam masa kira-kira setengah saat.

## F. Tindakan fail

- [ ] **F1. Enter.** Pilih satu fail dan tekan **Enter**.
  *Jangkaan:* fail dibuka dengan program lalainya. Pilih 20 fail dan tekan
  Enter: 16 dibuka dan mesej "16 / 20 dibuka" muncul.
- [ ] **F2. Ctrl+Enter.** *Jangkaan:* Explorer dibuka dengan fail itu
  dipilih.
- [ ] **F3. Ctrl+C.** Pilih fail, tekan **Ctrl+C**, kemudian tampal
  (Ctrl+V) dalam folder Explorer.
  *Jangkaan:* fail disalin (bukan dipindahkan).
- [ ] **F4. Ctrl+Shift+C.** Tampal dalam Notepad.
  *Jangkaan:* laluan penuh fail sebagai teks.
- [ ] **F5. Delete ke Tong Kitar Semula.** Cipta fail ujian di Desktop,
  cari dalam Cari, klik pada senarai, tekan **Delete**.
  *Jangkaan:* fail masuk ke Tong Kitar Semula (boleh dipulihkan), dan
  barisnya hilang dari hasil kira-kira 1 saat kemudian. Untuk fail pada
  pemacu USB (tiada Tong Kitar Semula): Windows bertanya "padam
  selama-lamanya?"; tekan **No** dan fail kekal.
- [ ] **F6. Delete semasa menaip.** Semasa kursor dalam kotak carian, tekan
  Delete.
  *Jangkaan:* hanya teks dalam kotak dipadam; tiada fail dihantar ke Tong
  Kitar Semula.
- [ ] **F7. Klik kanan.** Klik kanan satu baris hasil.
  *Jangkaan:* menu Explorer sebenar muncul pada penunjuk tetikus. Submenu
  "Send to" dan "Open with" menunjukkan ikon dan item. Shift+klik kanan
  menunjukkan item tambahan ("Copy as path"). "Properties" berfungsi. Esc
  menutup menu.
- [ ] **F8. Seret keluar.** Seret satu atau beberapa baris ke folder
  Explorer atau ke Desktop.
  *Jangkaan:* pemacu sama memindahkan fail, pemacu lain menyalin, tahan
  Ctrl untuk salin, tahan Alt untuk pintasan. Seret ke e-mel atau chat
  melampirkan fail. Esc membatalkan. Selepas melepaskan, baris tidak kekal
  kelihatan "ditekan" dan klik biasa terus berfungsi.

## G. Tema dan tetapan

- [ ] **G1. Gelap/cerah ikut Windows.** Dengan Cari terbuka, tukar Windows
  antara mod gelap dan cerah (Settings, Personalization, Colors, "Choose
  your mode").
  *Jangkaan:* tetingkap Cari bertukar mengikutnya tanpa dibuka semula.
- [ ] **G2. Tetapan disimpan.** Buka ⚙ (atau Tetapan dari dulang), tukar
  bahasa, tekan **Simpan**, tutup Cari (Keluar) dan buka semula.
  *Jangkaan:* pilihan masih ada (disimpan dalam
  `%LOCALAPPDATA%\Cari\settings.toml`).

## H. Pengindeks

- [ ] **H1. Pengindeks dibunuh semasa digunakan.** Dengan Cari terbuka dan
  pengindeks berjalan, dalam Task Manager tamatkan `cari.exe` yang
  Elevated = Yes.
  *Jangkaan:* baris "Pengindeks terputus; menyambung semula…" muncul, dan
  kira-kira 4 hingga 6 saat kemudian tetingkap bertukar ke mod perlahan dan
  mencari semula. Tiada ranap, tiada tetingkap tergantung.
- [ ] **H2. cari henti.** Buka Cari sebagai pentadbir (A1) supaya pengindeks
  berjalan. Dalam PowerShell biasa jalankan
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe status`: baris pertama
  `pengindeks: berjalan (laju)`. Kemudian jalankan
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe henti`.
  *Jangkaan:* mencetak "Pengindeks dihentikan." dalam masa kira-kira 3
  saat; pengindeks hilang dari Task Manager; `& C:\Users\Hariz\Projects\cari\target\release\cari.exe status`
  kini mencetak `pengindeks: tidak berjalan`. Jalankan
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe henti` sekali lagi: "Pengindeks tidak berjalan."
- [ ] **H3. Cangkuk ujian diabaikan oleh pengindeks release.** Keluar dari
  Cari. Dalam PowerShell **pentadbir**, jalankan
  `$env:CARI_PIPE='x'; & C:\Users\Hariz\Projects\cari\target\release\cari.exe --indexer`
  dalam satu tetingkap, kemudian dalam tetingkap PowerShell lain
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe henti`.
  *Jangkaan:* `%LOCALAPPDATA%\Cari\indexer\cari.log` mengandungi baris WARN
  "CARI_PIPE ignored", dan pengindeks memakai paip sebenar (henti
  menghentikannya dengan "Pengindeks dihentikan.").
- [ ] **H4. Log keluar menyimpan indeks.** Buka Cari sebagai pentadbir
  (A1) supaya pengindeks berjalan. Cipta fail baharu di Desktop bernama
  `ujian-logkeluar.txt` dan pastikan Cari menjumpainya. Kemudian log keluar
  dari Windows (Start, ikon akaun, **Sign out**) dan log masuk semula.
  Sebelum membuka Cari, dalam PowerShell biasa jalankan
  `& C:\Users\Hariz\Projects\cari\target\release\cari.exe cari ujian-logkeluar`.
  *Jangkaan:* semasa log keluar Windows mungkin memaparkan "Cari sedang
  menyimpan indeks" seketika; selepas log masuk semula, arahan itu mencetak
  laluan `ujian-logkeluar.txt` (indeks disimpan sebelum log keluar), dan
  `%LOCALAPPDATA%\Cari\indexer\cari.log` mengandungi baris
  "session end: stopping" diikuti "stopped". Padam fail ujian itu selepas
  semakan.

## I. Pemacu USB

- [ ] **I1. Eject semasa pengindeks berjalan.** Masukkan pendrive USB, tunggu
  Cari menunjukkan failnya. Klik ikon "Safely Remove Hardware" dan eject
  pendrive itu.
  *Jangkaan:* eject berjaya (tiada mesej "device is in use" kerana Cari),
  dan fail pendrive hilang dari hasil.
- [ ] **I2. Eject ditolak.** Masukkan semula pendrive, buka satu fail di
  dalamnya (contoh dokumen dalam Word) dan cuba eject.
  *Jangkaan:* Windows menolak eject (kerana Word). Tutup Word: Cari masih
  melihat pendrive dan fail baharu yang anda cipta di dalamnya muncul
  dalam carian.

## J. Untuk pembangun (pilihan)

- [ ] **J2. WM_CLOSE pada tetingkap dulang.** Dengan alat yang menghantar
  WM_CLOSE kepada tetingkap tersembunyi (contoh Spy++), tutup tetingkap
  `CariTrayWnd`.
  *Jangkaan:* Cari keluar dan ikonnya hilang dari dulang.
