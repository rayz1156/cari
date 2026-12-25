# Senarai semak manual Cari, Pelan 3 (pengedaran)

Langkah ini dibuat oleh pemilik (Boss), kerana ia memerlukan akaun GitHub,
kunci peribadi, gesaan UAC dan log masuk sebenar. Buat mengikut urutan:
M1 hingga M5, kemudian E1 hingga E6, kemudian K1 hingga K4. Tandakan `[x]`
pada setiap perkara yang lulus. Jika ada yang gagal, catat nombornya dan
apa yang berlaku, dan hantar log yang disebut.

Semua arahan ditaip dalam **PowerShell**. "Terminal pentadbir" bermaksud
PowerShell yang dibuka dengan klik kanan, **Run as administrator**. Folder
repo: `C:\Users\Hariz\Projects\cari`.

Sebelum M2, cawangan `pelan-3-pengedaran` mesti sudah digabung ke `main`.

## M. Langkah pemilik

- [ ] **M1. Pasangan kunci minisign.**

  Pasang minisign, kemudian buka terminal baharu (supaya PATH dikemas kini):

  ```powershell
  winget install jedisct1.minisign
  ```

  Dalam terminal baharu:

  ```powershell
  cd C:\Users\Hariz\Projects\cari
  $key = Join-Path $env:USERPROFILE 'cari-minisign.key'
  if (Test-Path -LiteralPath $key) { throw "$key sudah wujud: simpan kunci itu, jangan buat yang baharu" }
  if (-not (Select-String -LiteralPath keys\minisign.pub -SimpleMatch 'PLACEHOLDER' -Quiet)) { throw 'keys\minisign.pub sudah kunci sebenar: jangan gantikannya' }
  Remove-Item -LiteralPath keys\minisign.pub
  minisign -G -E -W -p keys\minisign.pub -s $key
  Get-Content keys\minisign.pub
  ```

  - Dua semakan `if` di atas berhenti jika kunci sebenar sudah ada, supaya
    kunci tidak tertimpa. Jangan sekali-kali tambah `-f` pada `minisign -G`.
  - `-E` wajib: minisign 2.x membuat kunci SLH-DSA secara lalai, dan Cari
    hanya menerima kunci Ed25519. Tandatangan SLH-DSA juga melebihi had
    4 KiB, jadi tiada salinan Cari akan menerima keluaran itu.
  - `-W`: tanpa kata laluan. Kunci ini hanya disimpan sebagai rahsia
    Actions dan dalam sandaran luar talian; kata laluan akan duduk dalam
    stor rahsia yang sama, jadi ia tidak menambah perlindungan.

  Jangkaan: `The secret key was saved as ...cari-minisign.key`, dan baris
  kedua `keys\minisign.pub` bermula dengan `RW`.

  Kemudian:

  ```powershell
  cargo test --workspace
  git add keys\minisign.pub
  git commit -m "keys: minisign public key"
  ```

  Jangkaan: semua ujian lulus. Simpan `cari-minisign.key` di dua tempat luar
  talian (contohnya pengurus kata laluan dan pemacu USB), kemudian padamnya
  daripada `%USERPROFILE%` selepas M2. **Jangan sekali-kali commit fail
  `.key`.** Jika kunci hilang, keluaran baharu tidak boleh ditandatangani
  untuk pengguna sedia ada.

- [ ] **M2. GitHub.**

  1. Cipta repo awam `cari` di akaun GitHub Boss (tanpa README, lesen atau
     .gitignore: repo ini sudah ada semuanya). Kemudian:

     ```powershell
     cd C:\Users\Hariz\Projects\cari
     git remote add origin https://github.com/<akaun>/cari.git
     ```

  2. **Pin setiap action kepada SHA commit penuh** (sebelum push pertama:
     aliran kerja tidak boleh berjalan dengan penanda `PIN_ME_`). Pasang dan
     log masuk GitHub CLI sekali:

     ```powershell
     winget install GitHub.cli
     gh auth login
     ```

     Kemudian, dalam terminal baharu:

     ```powershell
     cd C:\Users\Hariz\Projects\cari
     foreach ($f in '.github\workflows\ci.yml', '.github\workflows\release.yml') {
         $path = (Resolve-Path $f).ProviderPath
         $text = [IO.File]::ReadAllText($path)
         $text = [regex]::Replace($text, '([\w.-]+/[\w.-]+)@PIN_ME_(v[\w.]+) # TODO\(M2\)[^\r\n]*', {
             param($m)
             $repo = $m.Groups[1].Value
             $tag = $m.Groups[2].Value
             $sha = "$(gh api "repos/$repo/commits/$tag" --jq .sha)".Trim()
             if ($sha -notmatch '^[0-9a-f]{40}$') { throw "tiada SHA untuk $repo $tag" }
             "$repo@$sha # $tag"
         })
         [IO.File]::WriteAllText($path, $text)
     }
     Select-String -Path .github\workflows\*.yml -Pattern 'uses:' | Where-Object { $_.Line -notmatch '@[0-9a-f]{40} # v' }
     git diff --stat
     git commit -am "ci: pin actions to commit SHAs"
     ```

     Jangkaan: `Select-String ... Where-Object` tidak mencetak apa-apa (setiap
     `uses:` dipin kepada 40 aksara hex, dengan tag dalam komen), dan
     `git diff --stat` menunjukkan dua fail aliran kerja sahaja.

  3. Push:

     ```powershell
     git push -u origin main
     ```

  4. **Rahsia:** Settings → Environments → **New environment** → nama
     `release`. Dalam persekitaran itu:
     - **Required reviewers:** tambah akaun Boss.
     - **Deployment branches and tags:** pilih **Selected branches and
       tags** → **Add deployment branch or tag rule** → jenis **Tag**,
       corak `v*`.
     - **Environment secrets** → **Add secret**: nama
       `MINISIGN_SECRET_KEY`, nilai = seluruh kandungan
       `%USERPROFILE%\cari-minisign.key` (dua baris). Atau dari terminal:

       ```powershell
       Get-Content -Raw (Join-Path $env:USERPROFILE 'cari-minisign.key') | gh secret set MINISIGN_SECRET_KEY --env release
       ```

     Rahsia persekitaran (bukan rahsia repo) hanya boleh dibaca oleh kerja
     `sign-and-draft`, dan hanya selepas Boss meluluskannya.

  5. **Larian CI pertama:** Actions → **ci** (dicetuskan oleh push di
     langkah 3). Jangkaan: hijau. Jika ada ujian yang gagal hanya pada
     runner (contohnya tiada OpenGL desktop atau papan keratan interaktif,
     atau runner yang berjalan sebagai pentadbir mengambil laluan lain),
     hantar log larian itu kepada pembangun. Ujian itu akan dilangkau hanya
     apabila `GITHUB_ACTIONS=true` (mencetak `skipped on CI: <sebab>`), dan
     README dikemas kini dengan senarainya. Ia tetap berjalan secara
     tempatan.

- [ ] **M3. Keluaran pertama (0.2.0).**

  1. Dalam `Cargo.toml`, bawah `[workspace.package]`, tukar
     `version = "0.1.0"` kepada `version = "0.2.0"`. Kemudian:

     ```powershell
     cd C:\Users\Hariz\Projects\cari
     cargo update -w
     cargo test --workspace
     git commit -am "release: 0.2.0"
     git push origin main
     git tag v0.2.0
     git push origin v0.2.0
     ```

     `cargo update -w` mengemas kini `Cargo.lock` kepada versi baharu;
     tanpanya `--locked` dalam CI gagal.
  2. Actions → **release** → larian untuk `v0.2.0`. Kerja `build` berjalan
     dahulu; kemudian `sign-and-draft` menunggu: klik **Review
     deployments** → tandakan `release` → **Approve and deploy**.
  3. Jangkaan: kedua-dua kerja hijau. Releases menunjukkan draf `v0.2.0`
     dengan empat fail: `cari.exe`, `cari.exe.minisig`, `SHA256SUMS.txt`,
     `THIRD_PARTY_LICENSES.html`.
  4. Muat turun `cari.exe`, `cari.exe.minisig` dan `SHA256SUMS.txt` ke satu
     folder, kemudian dalam folder itu:

     ```powershell
     minisign -Vm cari.exe -P <baris kedua keys\minisign.pub>
     (Get-FileHash cari.exe -Algorithm SHA256).Hash.ToLower()
     Get-Content SHA256SUMS.txt
     ```

     Jangkaan: `Signature and comment signature verified` dan
     `Trusted comment: cari 0.2.0 x86_64-pc-windows-gnu`; cincang SHA256
     sama dengan baris dalam `SHA256SUMS.txt`. Buka
     `THIRD_PARTY_LICENSES.html`: senarai lesen kelihatan.
  5. Terbitkan draf: Releases → draf `v0.2.0` → **Edit** → **Publish
     release**. Hanya selepas itu kemas kini automatik nampak versi ini.

- [ ] **M4. Kemas kini hujung ke hujung.**

  1. Keluar dari Cari (menu dulang **Keluar**). Buat folder boleh tulis
     `%USERPROFILE%\CariUjian` dan letak `cari.exe` v0.2.0 (dari M3) di
     dalamnya. Jalankan ia (klik dua kali), kemudian keluar semula.
  2. Keluarkan v0.2.1: ulang M3 dengan `0.2.1` di tempat `0.2.0`
     (termasuk menerbitkan draf).
  3. Padam rekod kadar semakan dan mulakan semula v0.2.0:

     ```powershell
     Remove-Item "$env:LOCALAPPDATA\Cari\update-state.toml" -ErrorAction SilentlyContinue
     & "$env:USERPROFILE\CariUjian\cari.exe"
     ```

  4. Jangkaan: dalam masa 3 minit bar status menunjukkan
     **Dikemas kini ke 0.2.1**, dan `%USERPROFILE%\CariUjian\cari.old.exe`
     wujud. `%LOCALAPPDATA%\Cari\cari-ui.log` mengandungi
     `update: installed 0.2.1`.
  5. Keluar dari Cari, kemudian:

     ```powershell
     & "$env:USERPROFILE\CariUjian\cari.exe" --version
     ```

     Jangkaan: `cari 0.2.1`. Jalankan tetingkap sekali lagi; selepas ia
     bermula, `cari.old.exe` sudah tiada.

- [ ] **M5. Folder yang tidak boleh ditulis.** Dari terminal pentadbir,
  salin v0.2.0 ke folder yang pengguna biasa tidak boleh tulis:

  ```powershell
  New-Item -ItemType Directory "$env:ProgramFiles\CariUjianRO" | Out-Null
  Copy-Item <folder muat turun>\cari.exe "$env:ProgramFiles\CariUjianRO\cari.exe"
  ```

  Kemudian, dalam PowerShell **biasa** (bukan pentadbir), keluar dari Cari
  dahulu, dan:

  ```powershell
  Remove-Item "$env:LOCALAPPDATA\Cari\update-state.toml" -ErrorAction SilentlyContinue
  & "$env:ProgramFiles\CariUjianRO\cari.exe"
  ```

  Tunggu 3 minit. Jangkaan: tiada kemas kini (`cari.exe` dalam folder itu
  masih 0.2.0, tiada `cari.old.exe` atau `cari.new.exe`), dan
  `%LOCALAPPDATA%\Cari\cari-ui.log` mengandungi
  `update: skipped (folder not writable)`. Selepas itu keluar dari Cari dan
  padam folder `CariUjianRO` dari terminal pentadbir.

## E. Semakan pentadbir (mula bersama Windows, kemas kini salinan Program Files, buang)

Untuk E1 hingga E5, jalankan `%USERPROFILE%\CariUjian\cari.exe` (0.2.1,
dari M4). Lajur **Elevated** dalam Task Manager diterangkan dalam
`docs\manual-checklist-pelan-2.md`, "Sebelum mula" no. 4.

- [ ] **E1. Hidupkan: tepat satu UAC.** Tetapan → tandakan **Mula bersama
  Windows** → **Simpan**. Jangkaan:
  - tepat satu gesaan UAC; klik **Yes**;
  - notis "Cari kini bermula bersama Windows";
  - Task Scheduler (`taskschd.msc`) → folder **Cari** → tugas bernama SID
    anda (`S-1-5-21-...`), pencetus "At log on", "Run with highest
    privileges";
  - `Test-Path "$env:ProgramFiles\Cari\cari.exe"` memberi `True`;
  - `Get-ItemProperty HKCU:\Software\Microsoft\Windows\CurrentVersion\Run -Name Cari`
    menunjukkan `"C:\Program Files\Cari\cari.exe" --hidden`.

- [ ] **E2. Log masuk tanpa UAC.** Log keluar (Sign out), kemudian log
  masuk semula. Jangkaan: tiada gesaan UAC; ikon dulang Cari muncul tanpa
  tetingkap; `cari status` (atau
  `& "$env:ProgramFiles\Cari\cari.exe" status`) menunjukkan setiap volum
  NTFS dalam mod laju. Perhatikan juga K1 pada log masuk ini.

- [ ] **E3. Pengindeks mengemas kini salinan Program Files.**
  1. Keluarkan v0.2.2 (ulang M3 dengan `0.2.2`, termasuk menerbitkan draf).
  2. Hentikan pengindeks, kemudian padam rekod kadar semakannya dari
     **terminal pentadbir** (folder `indexer\` dilindungi; pengguna biasa
     tidak boleh memadam di situ):

     ```powershell
     & "$env:ProgramFiles\Cari\cari.exe" henti
     Remove-Item "$env:LOCALAPPDATA\Cari\indexer\update-state.toml" -ErrorAction SilentlyContinue
     ```

  3. Task Scheduler → folder **Cari** → tugas SID anda → klik kanan →
     **Run**.
  4. Jangkaan: dalam masa 3 minit,
     `& "$env:ProgramFiles\Cari\cari.exe" --version` mencetak `cari 0.2.2`
     (fail itu sudah diganti; pengindeks yang sedang berjalan kekal 0.2.1
     sehingga ia dimulakan semula). `%LOCALAPPDATA%\Cari\indexer\cari.log`
     mengandungi `update: installed 0.2.2` (baca dari terminal pentadbir
     jika fail itu tidak boleh dibuka). Buka tetingkap Cari (klik ikon dulang):
     bar status menunjukkan **Dikemas kini ke 0.2.2**.

- [ ] **E4. Matikan.** Tetapan → buang tanda **Mula bersama Windows** →
  **Simpan** → satu UAC → **Yes**. Jangkaan:
  - notis "Cari tidak lagi bermula bersama Windows";
  - Task Scheduler tiada lagi tugas SID anda dalam folder **Cari**;
  - `Get-ItemProperty HKCU:\Software\Microsoft\Windows\CurrentVersion\Run -Name Cari`
    memberi ralat (nilai tiada);
  - `Test-Path "$env:ProgramFiles\Cari"` memberi `False`. Jika exe itu
    sedang digunakan, folder itu hilang selepas komputer dimulakan semula:
    mulakan semula dan semak sekali lagi.

- [ ] **E5. `cari buang`.** Hidupkan semula pilihan itu (seperti E1), kemudian:
  1. Dalam PowerShell **biasa**:
     `& "$env:USERPROFILE\CariUjian\cari.exe" buang`, kemudian
     `$LASTEXITCODE`. Jangkaan: mesej yang meminta terminal pentadbir
     ("Jalankan `cari buang` dari terminal pentadbir ..."), kod keluar `2`.
  2. Dalam **terminal pentadbir**: arahan yang sama. Jangkaan: "Cari telah
     dibuang daripada komputer ini ..." (atau "... hilang selepas komputer
     dimulakan semula" jika exe sedang digunakan), kod keluar `0`. Tugas,
     nilai Run, `C:\Program Files\Cari` dan `%LOCALAPPDATA%\Cari\indexer`
     semuanya tiada. `%LOCALAPPDATA%\Cari\settings.toml` masih ada (folder
     data dipadam oleh pengguna sendiri).
  3. Butang dalam Tetapan: hidupkan semula pilihan itu (E1), kemudian
     Tetapan → **Buang Cari dari komputer ini** → klik sekali lagi untuk
     sahkan → satu UAC → **Yes**. Jangkaan: notis "Cari telah dibuang
     daripada komputer ini ..." dengan butang **Buka folder**; hasil yang
     sama seperti langkah 2.

- [ ] **E6. Semakan admin automatik.** Keluar dari Cari (menu dulang), kemudian
  dari terminal pentadbir:

  ```powershell
  powershell -ExecutionPolicy Bypass -File C:\Users\Hariz\Projects\cari\scripts\semak-admin.ps1
  ```

  Jangkaan: "SEMUA LULUS". Langkah Pelan 3 dalam ringkasan:
  `cari-win install`, `cari-shell autostart`, `cari-win secure_dir
  remove_all`, `cari-cli indexer (fail keadaan / state file)`, `cari-win
  userfile`. Setiap langkah gagal jika tiada ujian dijalankan. Jika ada
  GAGAL, hantar `C:\Users\Hariz\Projects\cari\target\semak-admin.log`.

## K. Semakan lain yang perlu orang

- [ ] **K1. `--hidden` pada log masuk.** Semasa E2, perhatikan bar tugas
  sejurus selepas log masuk. Jangkaan: tiada tetingkap Cari. Butang bar
  tugas mungkin berkelip sekejap (satu bingkai); catat jika ia kekal atau
  tetingkap muncul.

- [ ] **K2. UAC ditolak.** Dengan pilihan dimatikan: tandakan **Mula
  bersama Windows** → **Simpan** → pada gesaan UAC klik **No**. Jangkaan:
  kotak semak kembali tidak bertanda, notis "Kebenaran pentadbir ditolak;
  ..." muncul, dan tiada tugas, tiada nilai Run, tiada
  `C:\Program Files\Cari`. Kemudian hidupkan pilihan itu (Yes), buang
  tanda dan klik **No** pada UAC. Jangkaan: kotak semak kembali bertanda,
  notis yang sama, dan tugas, nilai Run serta folder masih ada. Matikan
  semula dengan **Yes** selepas itu.

- [ ] **K3. Akaun bukan pentadbir.** Jika ada akaun Windows standard pada
  PC: log masuk dengan akaun itu, jalankan `cari.exe`, buka Tetapan.
  Jangkaan: **Mula bersama Windows** dimatikan, dengan pembayang "Hanya ahli
  kumpulan Administrators boleh mengubah pilihan ini". Jika tiada akaun
  standard, catat "tidak diuji".

- [ ] **K4. Windows 10 (TLS 1.2).** Jika ada PC Windows 10 (1809 atau
  lebih baharu): ulang M4 langkah 1, 3 dan 4 di sana dengan v0.2.0 dan
  keluaran terbaharu yang diterbitkan. Jangkaan: kemas kini berjaya, dan
  `cari-ui.log` tidak mengandungi `update: failed` yang menyebut TLS atau
  sambungan selamat. Windows 10 tidak menyokong TLS 1.3 dalam WinHTTP; Cari
  jatuh balik kepada TLS 1.2. Jika tiada PC Windows 10, catat "tidak
  diuji".
