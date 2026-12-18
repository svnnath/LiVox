---
name: LiVox
description: Alat rekam & siaran langsung yang ringan, dengan tata letak OBS dan ruang kontrol siaran bernuansa matte charcoal.
colors:
  void: "#1E1F22"
  base: "#26272C"
  surface: "#2C2D31"
  raised: "#33343A"
  overlay: "#3B3D45"
  selected: "#3B3E48"
  hairline: "#43454E"
  hairline-strong: "#555863"
  text: "#F2F3F5"
  text-secondary: "#B5BAC1"
  text-faint: "#80848E"
  primary-fill: "#3175C5"
  primary-hover: "#4289DB"
  primary-pressed: "#2762A8"
  on-fill: "#FFFFFF"
  slate-blue: "#4782D6"
  slate-blue-bright: "#639AF0"
  slate-blue-wash: "#2E3A4D"
  tally-red: "#C93B46"
  tally-red-hover: "#DA4A55"
  tally-red-pressed: "#A82E38"
  tally-red-bright: "#ED5E68"
  tally-red-wash: "#47262B"
  caution-amber: "#E5B021"
  caution-amber-wash: "#463A1D"
  meter-green: "#43B581"
  meter-green-dim: "#243D31"
  meter-amber-dim: "#463A1D"
  meter-red-dim: "#47262B"
typography:
  heading:
    fontFamily: "Ubuntu-Light (egui proportional default), system CJK fallback"
    fontSize: "16px"
    fontWeight: 400
    lineHeight: 1.25
  title:
    fontFamily: "Ubuntu-Light (egui proportional default), system CJK fallback"
    fontSize: "12.5px"
    fontWeight: 400
    lineHeight: 1.2
    letterSpacing: "0.02em"
  body:
    fontFamily: "Ubuntu-Light (egui proportional default), system CJK fallback"
    fontSize: "12.5px"
    fontWeight: 400
    lineHeight: 1.3
  label:
    fontFamily: "Ubuntu-Light (egui proportional default), system CJK fallback"
    fontSize: "10.5px"
    fontWeight: 400
    lineHeight: 1.2
  telemetry:
    fontFamily: "Hack (egui monospace default)"
    fontSize: "11.5px"
    fontWeight: 400
    lineHeight: 1.2
rounded:
  none: "0px"
  xs: "2px"
  sm: "4px"
  md: "6px"
  pill: "9px"
spacing:
  hair: "2px"
  xs: "4px"
  sm: "6px"
  md: "8px"
  lg: "12px"
  xl: "16px"
components:
  button-primary:
    backgroundColor: "{colors.primary-fill}"
    textColor: "{colors.on-fill}"
    rounded: "{rounded.sm}"
    height: "34px"
  button-primary-live:
    backgroundColor: "{colors.tally-red}"
    textColor: "{colors.on-fill}"
    rounded: "{rounded.sm}"
    height: "34px"
  button-secondary:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.text}"
    rounded: "{rounded.sm}"
    height: "28px"
  button-utility:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.text-secondary}"
    rounded: "{rounded.sm}"
    height: "24px"
  dock-header:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.text-secondary}"
    typography: "{typography.title}"
    height: "24px"
    padding: "0px 8px"
  list-row:
    backgroundColor: "{colors.surface}"
    textColor: "{colors.text}"
    rounded: "{rounded.xs}"
    height: "26px"
  list-row-selected:
    backgroundColor: "{colors.selected}"
    textColor: "{colors.text}"
    rounded: "{rounded.xs}"
    height: "26px"
  tally-pill-live:
    backgroundColor: "{colors.tally-red}"
    textColor: "{colors.text}"
    typography: "{typography.telemetry}"
    rounded: "{rounded.pill}"
    height: "18px"
  tally-pill-standby:
    backgroundColor: "{colors.raised}"
    textColor: "{colors.text-secondary}"
    typography: "{typography.telemetry}"
    rounded: "{rounded.pill}"
    height: "18px"
  input-field:
    backgroundColor: "{colors.base}"
    textColor: "{colors.text}"
    rounded: "{rounded.sm}"
    height: "24px"
  settings-nav-item-active:
    backgroundColor: "{colors.selected}"
    textColor: "{colors.text}"
    rounded: "{rounded.xs}"
    height: "28px"
---

# Design System: LiVox

<!-- Status: diimplementasikan. Sumber kebenaran token di kode: src/app/theme.rs (konstanta + apply_theme + komponen bersama). Palet Yami lama sudah dihapus. -->

## Overview

**Creative North Star: "The Control Room"**

LiVox adalah ruang kontrol siaran yang muat di satu jendela. Ruangannya redup dan tenang, bukan hitam pekat: permukaan **matte charcoal** abu-abu hangat (gaya Rustcord / Discord Ash) disusun berlapis dengan selisih luminans kecil dan dipisahkan hairline 1px yang lembut, sehingga mata tidak lelah di sesi panjang dan gambar Preview serta lampu tally tetap jadi pusat perhatian. Setiap lampu punya arti. **Primary Blue** (biru khas Rustcord) hanya untuk aksi utama (Start Streaming, OK); hijau dipakai hanya di meter dan lampu koneksi. **Soft Slate-Blue** menandai apa yang dipilih, difokuskan, atau sedang aktif (bar baris terpilih, slider, layer terpilih, badge FX/MON/encoder). **Tally Red** hanya menyala ketika sesuatu benar-benar keluar dari mesin (LIVE, REC), saat clipping, mute, atau error.

Tata letak tetap milik OBS: Preview di tengah; Scenes, Sources, Audio Mixer, dan Controls berderet di bawah; Status Bar di dasar. Identitasnya datang dari ketegasan, bukan dekorasi: header dock yang rapat, bar indikator aktif di tepi kiri, meter yang berfungsi seperti instrumen, telemetri monospace yang angkanya tidak bergoyang, dan bingkai monitor studio di sekeliling Preview.

Yang secara eksplisit ditolak: palet abu-biru Yami/Qt OBS lama dan blok seleksi biru penuh; hitam pekat dan aksen neon/mint yang silau (revisi 1 memakai obsidian #0B0C0E + teal #2CC6B0 dan dinilai terlalu keras); gradasi ungu-pink, glow, neon, dan glassmorphism; emoji di UI; kartu di dalam kartu; indikator yang berkedip.

**Key Characteristics:**
- Matte charcoal berlapis (void → base → surface → raised → overlay) dengan hairline 1px yang lembut.
- Satu keluarga biru dengan dua tugas: biru primer (fill) untuk aksi utama, slate-blue untuk seleksi/fokus; hijau hanya untuk meter dan koneksi; merah disakralkan untuk tally.
- Status selalu terbaca lewat bentuk + label + warna, tidak pernah lewat warna saja.
- Padat dan rapat seperti alat profesional, tetapi setiap blok punya ruang napas di grid 4pt.
- Ikon digambar vektor dengan `egui::Painter` (stroke 1.5px, sudut bulat kecil).

## Colors

> **Catatan (Desember 2026):** palet charcoal di bawah sudah diganti empat tema yang bisa dipilih di Settings › General: Modern Dark (default), Modern Light, Vice City, dan Vice City Light. Nilai warna tiap tema ada di `src/app/theme.rs` dan `docs/superpowers/specs/2026-12-18-themes-design.md`. Peran warna di bawah (void, surface, primary, tally red, dan seterusnya) tetap berlaku, tetapi kode hex-nya sekarang milik tema Classic yang sudah dihapus.

Matte charcoal hangat dengan dua aksen kalem yang masing-masing punya satu tugas; warna lain adalah semantik siaran.

### Primary
- **Primary Blue** (#3175C5; hover #4289DB; pressed #2762A8), biru khas Rustcord (#337ACA) yang sedikit diperdalam supaya teks putih lolos AA: hanya untuk aksi utama: "Start Streaming" saat standby, OK di dialog, Download/Log in, "In use" di Font Browser, tombol Resume. Teks putih #FFFFFF (4.7:1; hover 3.6:1 hanya sesaat; pressed 6.2:1).
- **On Fill** (#FFFFFF): teks dan ikon di atas biru primer dan Tally Red.

### Secondary
- **Soft Slate-Blue** (#4782D6): seleksi dan fokus: bar indikator 3px baris terpilih (Scenes, Sources, sidebar Settings), isi slider volume, outline dan handle layer terpilih di Preview, kursor teks, tepi fokus, titik status Replay. Bukan untuk teks kecil (3.6:1).
- **Slate-Blue Bright** (#639AF0): teks/badge kecil (FX, MON, encoder, "Replay buffer active", tautan), outline hover layer, cincin handle slider saat aktif (4.9:1 di surface).
- **Slate-Blue Wash** (#2E3A4D): latar teks terseleksi dan item terpilih di dropdown, tombol hotkey yang menunggu kombinasi.
- **Selected** (#3B3E48): latar netral baris terpilih, selalu dipadukan dengan bar slate-blue.

### Semantic
- **Tally Red** (#C93B46; hover #DA4A55; pressed #A82E38): isian pill LIVE / REC, tepi Preview 2px saat live/rekam, tombol "Stop Streaming" saat live (teks putih 5.0:1).
- **Tally Red Bright** (#ED5E68): titik REC, error, zona clip meter (4.2:1 di surface, 4.5:1 di base; teks error dipakai pendek dan selalu dengan ikon/konteks).
- **Tally Red Wash** (#47262B): latar tombol mute saat aktif, zona clip meter yang redup.
- **Caution Amber** (#E5B021): reconnecting, frame drop, disk menipis, "mic muted while talking", pause (6.9:1). Selalu diiringi label.
- **Caution Amber Wash** (#463A1D): latar pill pause/connecting, zona kuning meter yang redup.
- **Meter Green** (#43B581; zona redup #243D31): hanya di meter audio dan lampu kesehatan koneksi (5.4:1). Hijau tidak dipakai untuk tombol: hijau berarti level aman dan koneksi sehat saja.

### Neutral
- **Void** (#1E1F22): latar di belakang kanvas Preview (bingkai monitor) dan celah antar dock.
- **Base** (#26272C): menu bar, status bar, isian input/search, kotak di dalam jendela (`inset_frame`), rel slider. Selisihnya dengan surface tipis (1.08:1), jadi input selalu diberi hairline.
- **Surface** (#2C2D31): badan dock, badan dialog dan jendela (Properties, Settings, Stats, Filters, Font Browser).
- **Raised** (#33343A): header dock, tombol sekunder, hover baris, strip info.
- **Overlay** (#3B3D45): hover tombol dan kontrol terangkat.
- **Hairline** (#43454E): semua garis 1px: tepi dock, pemisah header, tepi input, tepi dialog.
- **Hairline Strong** (#555863): tepi saat hover, garis acuan −20/−9 dB, bingkai badge, separator sidebar Settings.
- **Text** (#F2F3F5): teks utama (12.4:1 di surface).
- **Text Secondary** (#B5BAC1): label, judul dock, angka telemetri (7.1:1).
- **Text Faint** (#80848E): state disabled, ikon tidak aktif, layer tersembunyi. Hanya untuk teks non-esensial (3.7:1).

### Named Rules
**The Sacred Red Rule.** Merah hanya untuk LIVE, REC, clipping, dan error. Tombol destruktif biasa (Remove, Exit) tidak berwarna merah; tombol itu netral.

**The One Job Rule.** Biru primer (fill) hanya untuk aksi utama, slate-blue hanya untuk seleksi/fokus/aktif. Kalau sesuatu ingin "menonjol" tapi bukan salah satunya atau status siaran, berarti ia tidak boleh berwarna.

**The Never Color Alone Rule.** Setiap status berwarna juga punya bentuk (titik ●, ikon, bar) dan teks.

## Typography

**Proportional:** font proporsional bawaan `egui` (Ubuntu-Light), dengan font CJK sistem sebagai fallback. **Mono:** Hack, monospace bawaan `egui`. Tidak ada font tambahan yang dibundel: ukuran biner dan uji glyph adalah kontrak produk.

### Hierarchy
- **Heading** (16px): judul dialog (Settings, Profiles, Update). Hanya satu per dialog.
- **Title** (12.5px, `strong`): judul dock, judul grup di Settings/Properties. Title-case seperti sumbernya. Jangan diubah ke huruf besar, karena tes dock mencocokkan teks persis dari `tr!`.
- **Body** (12.5px, ukuran bawaan egui): baris list, label form, isi tombol. Tidak diperbesar supaya kontrak lebar Settings dan dock 900×620 tetap aman di 12 bahasa.
- **Label** (10.5px): status bar, catatan bantuan. Badge FX/MON/T## memakai Hack 10px.
- **Telemetry** (Hack 11.5px): semua angka yang berubah (timer, kb/s, fps, CPU, dB, Disk), dengan format lebar tetap (`{:>5.1}`) supaya digit tidak bergeser. Skala dB meter: Hack 8.5px.

Skala diatur di `theme::apply_theme` lewat `style.text_styles` (Small 10.5, Monospace 11.5, Heading 16; Body/Button tetap 12.5). Ukuran `FontId::proportional(13.5)` yang dulu di-hardcode di baris list diganti ke `TextStyle::Body`.

## Layout

- Grid 4pt: 2 / 4 / 6 / 8 / 12 / 16.
- Struktur OBS dipertahankan: `Panel::top("menu")` lalu `Panel::bottom("status")` lalu `Panel::bottom("docks")` (tinggi tetap `DOCK_HEIGHT` 256) lalu `CentralPanel` (Preview).
- Lebar dock tetap 19% / 24% / 31% / 26% dengan celah 4px berwarna `void`. Semuanya harus muat di 900×620 di 12 bahasa tanpa elipsis.
- Header dock tingginya ±24px, padding horizontal 8px, isi dock berpadding 6px.
- Preview: kanvas berada di dalam bingkai `void` 6px. Strip info 20px (`PREVIEW_STRIP`) di bawah kanvas: `W×H · fps · zoom%` (Hack 11px) di kiri, tally di kanan; info kiri disembunyikan kalau jendela terlalu sempit.
- Dialog Settings: lebar tetap 660 (kontrak tes), sidebar 130, separator `hairline-strong`, isi di-scroll, tombol OK/Cancel di footer kanan dengan garis hairline di atasnya.

## Elevation & Depth

Datar dengan lapisan tonal. Tidak ada drop shadow di panel atau dock; kedalaman datang dari urutan luminans `void < base < surface < raised < overlay` dan hairline 1px. Pengecualian: jendela mengambang (Properties, Audio Filters, Stats, Font Browser) dan modal memakai shadow `egui` yang lembut supaya terpisah dari Preview.

Shadow jendela: offset (0,4) blur 14, hitam 31%; popup: (0,2) blur 8, hitam 27%. Diredam supaya tidak menghitamkan charcoal di sekitarnya.

**The Flat Dock Rule.** Dock tidak pernah punya bayangan atau gradasi. Kalau perlu pemisahan, pakai hairline.

## Shapes

- Radius: 0 untuk kanvas Preview (gambar asli tidak dibulatkan); 2px untuk baris list, segmen meter, handle; 4px untuk tombol, input, dock; 6px untuk dialog dan jendela; pill (9px) untuk tally.
- Bar indikator aktif: 3px × tinggi baris, menempel di tepi kiri, tanpa radius di sisi luar.
- Hairline selalu 1px `StrokeKind::Inside` supaya tidak melebar ke luar rect.
- Ikon: digambar dengan `Painter`, stroke 1.5px, kotak 12–14px, warna `text` (aktif), `text-faint` (disabled), `on-fill` (di atas biru primer/merah).

## Components

**Dock.** Tegas dan rapat. Badan `surface`, tepi hairline, radius 4. Header `raised` 24px dengan judul Title `text-secondary` dan hairline di bawahnya. Toolbar ada di dasar dock, di atas hairline.

**List Row (Scenes, Sources).** Diam: tanpa isi (transparan di atas surface). Hover: `raised`. Terpilih/aktif: isi `selected` + bar 3px `slate-blue` di kiri, teks `text`. Layer tersembunyi: teks `text-faint`. Ikon mata/gembok di kiri memakai `text-secondary`. Tinggi 26 (Sources) / 24 (Scenes).

**Toolbar Button.** Ikon vektor 24×22 tanpa isi saat diam, hover `overlay`, disabled `text-faint`. Tooltip wajib.

**Buttons (Controls).** Tiga tingkat yang jelas:
- *Primary* (Start Streaming): tinggi 34, isi `primary-fill` (hover/pressed sesuai token), teks `on-fill`. Saat live berubah jadi *Primary Live* (Stop Streaming): isi `tally-red`, teks `on-fill`, dengan titik ● di kiri.
- *Secondary* (Start/Stop Recording, Replay Buffer): tinggi 28, isi `raised`, hairline. Saat aktif: titik `tally-red-bright` (REC; amber saat pause) atau slate-blue (Replay) di depan teks (hanya kalau muat), plus tombol ikon Pause/Save 28×28 di kanan.
- *Utility* (Stats, Settings, Exit): tinggi 24, transparan sampai di-hover, teks `text-secondary`, di bawah hairline. Satu baris kalau ketiganya muat, kalau tidak dua baris (Stats · Settings / Exit).
- Warna tombol dipasang lewat `theme::toned(ui, Tone, …)`, bukan `Button::fill`, supaya hover dan press tetap hidup.

**Tally Pill.** 18px, radius pill, teks Hack 11.5. Standby: `raised` + hairline + cincin kosong + `tr!("En espera", "Standby")`. Live: `tally-red` + titik putih + "LIVE 01:23:45". Rekam: `tally-red` + titik + "REC 00:12:03". Pause: `caution-amber-wash` + dua bar + "REC …". Connecting/Reconnecting/Error: amber dengan teks status. Live dan rekam bersamaan: dua pill berdampingan. Titik dan bar digambar `Painter` (bukan glyph). Tidak pernah berkedip.

**Preview Frame.** Kanvas di atas `void`. Saat live/rekam, tepi 2px `tally-red` di sekeliling kanvas. Seleksi layer: outline 1.5px `slate-blue`, handle 8 buah berukuran 7px dengan isi `text` dan tepi `slate-blue`. Hover layer: outline 1px `slate-blue` 50%.

**Audio Channel Strip.** Baris 1: nama (Body) · badge FX/MON (`slate-blue-bright`) dan T## (secondary), Hack 10px berbingkai `hairline-strong` · nilai dB (Telemetry, rata kanan). Menu perangkat memakai ikon titik tiga. Baris 2: meter stereo (2 bar × 4px, celah 1px, segmen zona redup), peak hold 2px, garis referensi −20 / −9 dB hairline-strong, garis 0 dB `text-secondary`, label skala Hack 8.5px `text-secondary`. Segmen zona dipisah celah 1px. Baris 3: slider (track `raised`, isi `slate-blue`, handle `text`) · mute (ikon speaker; saat mute isi `tally-red-wash`, ikon `tally-red-bright`) · gear (DSP). Antar channel dipisah hairline, bukan ruang kosong.

**Status Bar.** `base`, tinggi 24, hairline di atas. Kiri: pesan status (Label; error `tally-red-bright`). Kanan, slot telemetri dengan lebar minimum tetap (Telemetry): tally · kb/s · drop · fps · encoder · CPU · Disk. Antar slot dipisah titik tengah `text-faint`.

**Settings Sidebar.** Item 28px, diam transparan. Aktif: isi `selected` + bar 3px `slate-blue` di kiri, teks `text`. Hover: `raised`. Separator vertikal hairline. Judul grup di halaman: Title + hairline di bawahnya.

**Inputs & Combo.** Isi `base`, tepi hairline, radius 4, tinggi 24. Hover: tepi `hairline-strong`. Fokus/terbuka: tepi `slate-blue`. Search combo memakai pola yang sama.

## Do's and Don'ts

### Do:
- **Do** memakai `primary-fill` (#3175C5) hanya untuk aksi utama, dan `slate-blue` (#4782D6) hanya untuk seleksi, fokus, dan status "aktif tapi tidak siaran" (Replay, MON, FX).
- **Do** memisahkan area dengan hairline 1px (#43454E), bukan bayangan.
- **Do** menampilkan semua angka yang berubah dengan monospace Hack di slot yang lebarnya stabil.
- **Do** menggambar ikon dengan `egui::Painter`, atau memakai karakter yang lolos `every_symbol_in_the_window_has_a_glyph`.
- **Do** menambah setiap `tr!` baru ke 10 tabel `src/i18n/*.rs` dalam commit yang sama.
- **Do** menguji di 900×620 dan 1280×720, di bahasa terpanjang (de, ru, pl) dan CJK.

### Don't:
- **Don't** memakai merah di luar LIVE/REC/clip/error, termasuk untuk tombol Exit atau Remove.
- **Don't** memakai gradasi, glow, neon, glassmorphism, atau pasangan ungu-pink.
- **Don't** memakai emoji atau glyph ikon dari font emoji.
- **Don't** menumpuk Frame berisi di dalam Frame berisi (kartu di dalam kartu); di dalam dock cukup hairline.
- **Don't** membuat indikator berkedip atau animasi dekoratif. Transisi state ≤ 150 ms dan hanya untuk hover/press.
- **Don't** mengubah urutan atau posisi panel OBS (Preview, Scenes, Sources, Audio Mixer, Controls, Status Bar).
- **Don't** mengubah judul dock ke huruf besar lewat kode, karena tes dock membandingkan teks persis.
