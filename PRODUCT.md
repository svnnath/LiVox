# Product

<!-- impeccable:product-schema 1 -->

## Platform

desktop

Aplikasi desktop native (Windows dan Linux) dibangun dengan Rust + `eframe`/`egui 0.38` (renderer `glow`). Bukan web: alat HTML/CSS (detector, live mode, browser overlay) tidak berlaku.

## Users

- **Primer: streamer & kreator yang siaran langsung sendirian** (gaming, TikTok LIVE, talk/podcast, tutorial) di PC kelas menengah. Situasinya: di tengah siaran, mata kebanyakan di game/chat, dan aplikasi ini hanya dilirik sekilas untuk tahu "apakah saya sedang LIVE, apakah audio masuk, apakah ada frame drop".
- **Pengguna lama OBS Studio** yang ingin alat lebih ringan. Mereka sudah hafal tata letak OBS (Preview di atas; Scenes, Sources, Audio Mixer, Controls di bawah; Status Bar; dialog Settings & Properties) dan tidak mau belajar ulang.
- **Perekam layar** (rekaman lokal dan replay buffer) yang memakai alat yang sama tanpa siaran.

## Product Purpose

LiVox adalah studio rekam & siaran langsung native Rust yang kecil (satu `.exe` di Windows) untuk merekam dan siaran langsung dengan beban CPU/RAM serendah mungkin. LiVox dibangun di atas RustKam, yang sendiri dibangun di atas Obs Lite (`25Dark25/ObsLite`, MIT) dan menambahkan multi-scene berbasis compositor D3D11, RTMP & multistream, TikTok LIVE, Browser Source, DSP audio & multi-track, HEVC/AV1, Profil, dan Font Browser.

Sukses berarti: pengguna OBS bisa mulai siaran dalam hitungan menit tanpa tutorial, status siaran terbaca dalam sekali lirik, dan aplikasi tetap ringan saat siaran berjalan.

## Positioning

Sama-sama "OBS-like", tetapi jauh lebih kecil dan hemat sumber daya: tidak ada bundled browser engine besar, encoder hardware langsung (Quick Sync/NVENC/AMF/VA-API), frame tetap di GPU. Tata letaknya sengaja mengikuti OBS supaya kebiasaan pengguna tetap terpakai, tetapi identitas visualnya sendiri.

## Operating Context

- Dipakai saat sedang siaran: jendela sering kecil (uji minimum 900×620), bersebelahan dengan game, chat, atau dasbor TikTok. Hotkey global bekerja walau jendela diminimalkan atau masuk tray.
- Sesi panjang (berjam-jam) di ruangan gelap: UI gelap wajib, kedipan dan animasi harus minim.
- Teks antarmuka dalam 12 bahasa (Spanyol sebagai sumber `tr!(es, en)`, Inggris, plus 10 tabel di `src/i18n/*.rs`: de, fr, id, it, ja, pl, pt_br, ru, zh_hans, zh_hant). Teks CJK memakai font sistem; kalau tidak ada, UI jatuh ke bahasa Inggris.

## Capabilities and Constraints

- Area yang wajib tetap di tempat yang sama seperti OBS: Preview (tengah), dock Scenes / Sources / Audio Mixer / Controls (bawah, kiri→kanan), Status Bar (paling bawah), Menu bar (atas), dialog Settings (General, Stream, Output, Audio, Video, Hotkeys), jendela Properties, Audio Filters, Stats, Font Browser, Profiles.
- Interaksi yang tidak boleh mundur: drag/resize preview dengan 8 handle, transform/arrange, region pick, drag webcam, combo dropdown dengan pencarian (font, game TikTok), multistream per-target, login & room TikTok, DSP per channel, monitoring, multi-track, profil, Font Browser, hotkey (2 kombinasi per aksi + push-to-talk), tray.
- Teknis: murni `egui 0.38` (`Visuals`, `Frame`, `Painter`), tanpa crate UI berat baru. Font hanya default `egui` (+ font CJK sistem); setiap karakter non-ASCII di `src/app.rs` dan `src/app/*.rs` harus punya glyph (test `every_symbol_in_the_window_has_a_glyph`).
- Setiap `tr!(...)` baru wajib diterjemahkan di 10 tabel (test `every_table_translates_every_text_with_the_same_holes`).
- Test tata letak yang ada adalah kontrak: dialog Settings punya lebar sama di semua halaman & bahasa tanpa teks terpotong; keempat dock muat di jendela 900×620 di semua bahasa tanpa elipsis; tombol dialog Update tetap di dalam dialog.

## Brand Commitments

- Nama produk: **LiVox** (`livox`), repo `svnnath/LiVox`. Ikon saat ini (`assets/icon.png`) hanya pengganti sementara: "LV" putih di atas persegi ungu, sampai logo final siap. Proyek independen, tidak berafiliasi dengan OBS Project maupun Obs Lite; jangan pakai logo, nama tema ("Yami"), atau aset OBS sebagai identitas.
- Familiar seperti OBS dalam tata letak dan istilah; berbeda dalam identitas visual.
- Merah dikhususkan untuk status LIVE/REC dan clipping (kesepakatan pengguna).

## Evidence on Hand

- `README.md`: ringkasan fitur LiVox (tanpa angka benchmark; angka lama milik Obs Lite tidak dipakai).
- `docs/images/main-window.png`: tangkapan layar jendela utama LiVox (diambil ulang sebelum rilis).
- Tidak ada testimoni, jumlah pengguna, atau benchmark terhadap OBS untuk fitur fork ini; jangan dikarang.

## Product Principles

1. **Lirik sekali, tahu semuanya.** Status siaran, rekaman, audio, dan kesehatan encoder harus terbaca dalam satu lirikan dari jarak duduk normal.
2. **Kebiasaan OBS adalah aset.** Posisi, nama, dan urutan panel mengikuti OBS; perubahan hanya pada kualitas, bukan lokasi.
3. **Ringan adalah fitur.** Tidak ada repaint, animasi, atau dependensi yang menambah biaya tanpa membawa informasi.
4. **Status lebih dulu dari dekorasi.** Warna hanya dipakai untuk membawa arti (live, rekam, peringatan, pilihan), bukan untuk hiasan.
5. **Tidak ada yang hilang di bahasa lain.** Setiap label muat dan terbaca di 12 bahasa.

## Accessibility & Inclusion

- Kontras teks utama minimal 4.5:1 terhadap permukaannya; status tidak boleh hanya dibedakan lewat warna (selalu ada label, ikon, atau bentuk).
- Semua aksi utama punya hotkey; UI tidak boleh bergantung pada hover saja untuk informasi penting.
- Tanpa animasi berkedip untuk indikator LIVE/REC (aman untuk sesi panjang dan pengguna yang sensitif terhadap kedipan).
