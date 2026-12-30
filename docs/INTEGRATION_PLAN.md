# KasmayanStream — Entegrasyon Planı (Windows prototipi)

Tarih: 2026-12-03. Yöntem: hedefli dosya/manifest/grep incelemesi. **Hiçbir referans derlenmedi veya çalıştırılmadı**; "çalışır" ifadeleri kodun/belgenin iddiasıdır. Referanslar değiştirilmedi. Önceki analiz: `REFERENCE_AUDIT.md`.

## 1. Karar özeti
| Bileşen | Rol | Durum |
|---|---|---|
| `vayou-slint` (MIT) | Uygulama çekirdeği: Slint UI, libmpv, ses, altyazı, çeviri | **Temel.** Kökte yeni crate olarak kopyalanır, üzerine modül eklenir. |
| Rust Edition | `models`, `database`, `plugins` (~1.6k satır) | **Kısmi, izin kapısı arkasında** (B1). Motoru (`engine.jar`) kullanılamaz. |
| SkyStream `cs3_engine` (GPL) | `.cs3` motoru, ayrı JVM, stdio RPC | **Motor olarak bu.** Kaynak + hazır jar'lar mevcut. |
| CS3D (GPL) | Yalnızca AppContainer sandbox | Somut eksik: SkyStream masaüstünde sandbox yok. Sadece `isolate/AppContainerLauncher.kt` + `sandbox/SandboxRules.kt` Rust'a uyarlanır. |
| CloudStream upstream | API/format referansı | Kod alınmaz. |
| SkyStream iOS | — | Analiz edilmedi (kapsam dışı). |

Lisans: GPL izni verildiği için proje **GPL-3.0** varsayılır (Vayou MIT → uyumlu; Slint lisansı ayrıca doğrulanacak, B5).

## 2. Vayou Slint
- Tek crate, `src` ≈ 8.9k satır Rust + `ui/*.slint` ≈ 2.9k satır. Çalışma anı: mpv child HWND (`vo=gpu-next`, `d3d11va`, kare CPU'ya inmez) + Slint owned overlay (`src/win/windows.rs`, 1262 satır).
- Bağımlılıklar (`Cargo.toml`): slint ~1.16 (`unstable-winit-030`, femtovg), windows 0.59, libloading (libmpv dlopen), reqwest 0.12 + **rustls**, tokio, minisign-verify, self-replace, rfd, serde.
- Derleme gereksinimi: Rust **1.98.0** (`rust-toolchain.toml`), MSVC Build Tools; `libmpv-2.dll` + `ffmpeg.exe` repoda yok (~220 MB), `binaries/` altına konur. `build.rs` yalnızca slint-build + exe ikon kaynağı.
- Korunacak (dokunma): `src/mpv/*`, `src/win/*`, `src/bridge/{playback,tracks,video,window,panels,keys}.rs`, `src/translate_job.rs`, `src/services/{translate,tracks,playback,opensubtitles,subtitle_extract}.rs`, `keybindings.rs`, `ui/theme.slint`, `ui/widgets.slint`.
- Linux yolları (`video_render.rs`, `win/linux.rs`, `appearance.rs`) prototipte kullanılmaz; silmek gereksiz refactor, `cfg(unix)` olarak bırakılır.
- Yerel dosya oynatıcısı: katalog, arama, eklenti, ağ başlığı yok. `bridge/app.rs:211` http(s) yolunu zaten kabul ediyor; **başlık/referer/UA geçişi doğrulanmadı** (`mpv/player.rs` içinde property ayarı var mı bakılacak).
- Repoda `data/cauri.db*` var → alınmaz.

## 3. Rust Edition — Tauri'den bağımsız modüller
`src-tauri/src` ≈ 8k satır. Tauri'ye bağlı olanlar: `lib.rs` (2198, komutlar), `player.rs` (1035, Tauri penceresine `wid`), `downloader.rs` (1315, `AppHandle`).

| Modül | Satır | Tauri bağı | Karar |
|---|---|---|---|
| `models.rs` | 337 | yok | **Al** (motor JSON şemasıyla eşleşmesi doğrulanacak) |
| `database.rs` | 736 | yok (rusqlite) | **Al.** Tablolar: `watch_history`, `watchlist`, `repositories`, `installed_plugins`, `search_history`, `app_settings`, `downloads` |
| `plugins.rs` | 520 | yok | **Al, düzelt:** `danger_accept_invalid_certs(true)` (`:25`) kaldır; yalnız HTTPS; yönlendirme sınırı; düz kısa kod (`cutt.ly`) çözümü yok, yalnız `!` → `py.md` var; indirmede bütünlük/boyut sınırı; `%USERPROFILE%\.cloudstream_desktop` yolu → app data. |
| `directories.rs` | 226 | yok | İhtiyaç olursa |
| `subtitles.rs`, `videoskip.rs` | 47 / 71 | yok | Alma (Vayou kapsıyor / ertelenir) |
| `proxy.rs` | 294 | yok (axum) | **Alma**; CORS `Any`, token yok, TLS kapalı (`:36,44-47`). Gerekirse sıfırdan, token'lı. |
| `engine.rs` + `providers/` | 619 + 311 | yok | **Alma.** Var olmayan `engine.jar`'a HTTP istemcisi (aşağıda). |
| `gpu_video_processing.rs` | 245 | yok (winapi) | Alma (Vayou'da karşılığı var) |
| `player.rs`, `downloader.rs`, `lib.rs` | — | var | Alma |

Kopyalamadan önce: `Cargo.toml`'daki `rusqlite` (`bundled`, C derlemesi) Vayou'ya yeni bağımlılık olur; `reqwest` zaten var (features farkı: `cookies`, `stream`).

## 4. `.cs3` motoru — gerçek durum
**Rust Edition `engine.jar`:**
- Repoda `engine.jar` ve kaynağı **yok**; `stubs/` yalnızca 16 dosyalık Android taslağı. Ana sınıf `com.lagradost.cloudstream.desktop.MainKt` yalnızca `tauri.conf.json`/`engine.rs`'te geçiyor; hiçbir referans repoda kaynağı bulunamadı.
- `engine.rs:377-404`: `-Xverify:none -noverify -XX:-BytecodeVerificationLocal -XX:-RewriteBytecodes`, `--server --port 45732` (kimlik doğrulamasız loopback HTTP). Bayt kodu doğrulamasını kapatır → kullanılamaz.
- Sonuç: kaynağı/provenansı/lisansı bilinmeyen ikili. **Kullanılmaz.**

**SkyStream `cs3_engine` (seçilen):**
- Kaynak: `packages/cs3_engine/engine/{engine-core,engine-jvm,app-shims,android-stubs,framework-gen,ui-core}`; GPL-3.0.
- Hazır jar'lar commit'li: `assets/engine/` (~78 jar + 1 aar; dex-translator 2.4.38, jsoup, NiceHttp, NewPipeExtractor, kotlin 2.4, jackson, coroutines). `m2/` = upstream CloudStream `library` (pinli commit + 1 yama).
- Giriş: `engine-jvm/.../jvm/Main.kt` → `--stdio <dataDir>` (satır başına 1 JSON istek/yanıt, `id` ile eşleşir; id'siz satır = olay), `--scan <dataDir> <dir>`. stdout yalnızca protokol; log stderr'e.
- RPC: `hello, loadPlugin, unloadPlugin, reloadPlugin, providers, mainPage, search, load, loadLinks, setRepositories, setLanguage, setClearances, web*, openSettings/openPopups/uiAction/closeUi` (`Engine.kt:217-259`).
- stdin kapanınca motor 5 sn içinde çıkar → yetim süreç riski düşük.
- Dart tarafı JVM'i `Process.start` ile sandbox'sız açıyor (`lib/cs3_engine.dart:299`); `-noverify` benzeri bayrak yok. Classpath/ana sınıf kurulumu bu dosyadan teyit edilecek.
- Çalışma zamanı: JDK 17+; masaüstü paket için `tool/build_runtime.dart` (jlink, 66 MB imaj; **Dart gerektirir**). Jar yeniden derleme: JDK 17+ ve Android SDK API 36 (`tool/build_engine.sh`).
- Cloudflare/WebView (`web*`, `setClearances`) Flutter tarafına bağlı; bizde karşılığı yok → Cloudflare korumalı eklentiler başta çalışmaz (B6).

## 5. Entegrasyon için minimum değişiklikler
1. **Yeni crate** `TurkoStream/` kökünde: Vayou `src/`, `ui/`, `build.rs`, `app.rc`, `Cargo.toml`, `rust-toolchain.toml` kopyası (MIT notu + `THIRD_PARTY.md`). Workspace/refactor yok; yeni kodlar modül olarak eklenir:
   - `src/catalog/` ← `models.rs`, `database.rs`, `plugins.rs` (Rust Edition, düzeltmeli)
   - `src/engine_host/` — yeni: `tokio::process` + JSON satır istemcisi (`id` eşleme, zaman aşımı, boyut sınırı, `serde` katı şema), tembel başlatma, boşta kapatma.
   - `src/engine_host/sandbox.rs` — CS3D `AppContainerLauncher` mantığının `windows` crate karşılığı (CreateAppContainerProfile, proc-thread attribute, Job Object, pipe).
2. **Vayou değişiklikleri:**
   - `src/update.rs`: `UPDATE_FEED=github.com/0hgawa/vayou-slint…` ve `UPDATE_PUBKEY` Ohgawa'ya ait → **olduğu gibi bırakılırsa KasmayanStream, Vayou ikilileriyle güncellenir.** Modül devre dışı bırakılır; kendi anahtar/feed'imiz olunca açılır.
   - `file_assoc.rs`: medya türlerini sistem genelinde kaydeder → kullanıcı onayına bağla.
   - Uygulama adı/veri dizini/ayar yolu/`vayou.nsi` yeniden adlandırma.
   - `translate`: varsayılan hedef `tr`; Google uç noktaları için açık onay + uyarı (altyazı metni 3. tarafa gider).
   - Oynatma girişine `(url, headers, referer, user_agent, altyazı listesi)` — `mpv/player.rs`'e yalnızca eksikse property ayarı eklenir.
3. **Yeni Slint ekranları** (Vayou'da yok): Repo ekle, Ana sayfa, Arama, Detay/Bölümler, Kütüphane/Devam et. `theme.slint`/`widgets.slint` yeniden kullanılır.
4. **Paketleme:** `engine/` altında SkyStream jar'ları (kaynak commit `f5523ae` kaydıyla) + jlink JRE; libmpv/ffmpeg Vayou'daki gibi yanında.

## 6. Güvenlik kontrolü
| Konu | Bulgu | Eylem |
|---|---|---|
| TLS — Rust Edition | `danger_accept_invalid_certs(true)`: `plugins.rs:25`, `providers/engine.rs:33`, `proxy.rs:36`, `subtitles.rs:13`, `downloader.rs:129` | Alınan kodda kaldırılır; `grep danger_accept` CI kapısı. |
| TLS — Vayou | `danger_accept\|telemetry\|analytics\|sentry` taraması: eşleşme yok. reqwest `rustls-tls` | Sorun yok. |
| TLS — SkyStream motoru | `TrustManager\|hostnameVerifier\|trustAll\|sslSocketFactory` (test dışı): eşleşme yok | Gerçek eklentiyle ayrıca doğrula. |
| İzolasyon | Rust Edition: yok, port bazlı `taskkill`. SkyStream masaüstü: sandbox yok. CS3D: AppContainer + Job Object (stdio, loopback kapalı, `internetClient`) | CS3D modeli Rust'a. **Sandbox'sız sürüm yalnızca dev spike; yayın yok.** |
| IPC | Rust Edition: kimliksiz loopback HTTP + `CorsLayer::Any`. SkyStream: stdio | stdio kullan; port açma. |
| JVM doğrulama | Rust Edition `-noverify` | Yasak; `VerifyError` çıkarsa motor tarafında çöz. |
| Updater | Vayou: 3. taraf feed + 3. taraf minisign anahtarı (`update.rs:38,49`) | Devre dışı bırak (yukarıda). |
| Telemetri | Taranan 3 repoda (Vayou, Rust Edition `Cargo.toml/tauri.conf.json/package.json`, SkyStream `pubspec.yaml`) analytics/sentry/firebase/telemetry yok | Bağımlılık eklerken `cargo deny` + yeniden tara. |
| Tedarik zinciri | Rust Edition `libmpv-2_x64.zip` kaynağı belirsiz; Vayou libmpv/ffmpeg indirme kaynağı README'de (mpv-player-windows, gyan.dev) | Hash + sürüm kaydı; kaynak doğrulanmadan paketlenmez. |
| Gizlilik | Vayou çeviri: resmi olmayan Google uç noktaları; OpenSubtitles eski REST (`rest.opensubtitles.org`) | Onay + sağlayıcı değiştirilebilirliği ileride. |

## 7. Engeller
- **B1 — Rust Edition izin kaydı:** lisans dosyası yok; izin yazılı kapsam olarak `docs/PERMISSIONS.md`'ye (kim, ne zaman, kapsam: değişiklik + açık kaynak yeniden dağıtım, kanıt) girmeden `references/Cloudstream-Desktop-App` kodu kopyalanmaz.
- **B2 — JDK 17+ yok** (`java` bulunamadı). Motor spike'ı için gerekir; sistem geneli kurulum → onay.
- **B3 — libmpv-2.dll / ffmpeg.exe yok**; kaynak ve lisans (LGPL/GPL derleme) seçilmeli. Vayou ve Rust Edition'ın paketli DLL'leri doğrulanmadı.
- **B4 — Derleme doğrulanmadı:** MSVC Build Tools durumu bilinmiyor; Vayou hiç derlenmedi. (Rust 1.98.0 yerelde mevcut, aşağıdaki nota bak.)
- **B5 — Lisans:** Slint lisans modeli (GPL-3 uyumu) ve libmpv/FFmpeg dağıtım biçimi doğrulanmadı.
- **B6 — Cloudflare/WebView:** `web*` RPC'leri karşılıksız; "WebView yok" kuralı vs. eklenti uyumu → kullanıcı kararı.
- **B7 — Uyumluluk oranı bilinmiyor:** SkyStream motoru gerçek eklentilerle (özellikle CS3D'ye göre) ölçülmedi. En büyük risk.
- **B8 — Bellek:** CS3D ölçümü worker ~430 MB; SkyStream JVM bayrakları/RSS ölçülmedi. Hedefle (minimum RAM) çelişebilir.
- **B9 — Yeni bağımlılık onayı:** `rusqlite` (bundled), olası `uuid`/`zip` — uygulama aşamasında tek tek onaylanır.

## 8. İlk Windows prototipi — kısa plan
Çıkış kriteri: *repo ekle → eklenti kur → ara → bölüm seç → mpv'de oynat → kaldığın yerden devam*, gerçek bir eklentiyle.

| # | Adım | Ölçüt |
|---|---|---|
| 0 | Kapılar: B1 kaydı, JDK 17+, libmpv/ffmpeg kaynağı onayı | Kullanıcı onayı |
| 1 | **Spike-motor:** `java -cp assets/engine/* … --stdio` ile `hello → loadPlugin → providers → search → load → loadLinks`, ≥3 gerçek `.cs3` | Başarı oranı, soğuk başlatma süresi, RSS (yükleme sonrası/boşta) |
| 2 | **Spike-oynatıcı:** Vayou'yu olduğu gibi derle, yerel + http(s) akış oynat | `hwdec-current=d3d11va`, düşen kare, CPU/RSS tabanı |
| 3 | Kök crate + yeniden adlandırma + updater kapatma | `cargo build` + adım-2 ölçümleri tekrar |
| 4 | `catalog/` (models/db/plugins, TLS düzeltmeli) | Birim testleri; bozuk zip/eksik alan/http reddi |
| 5 | `engine_host/` (sandbox'sız, yalnız dev) + oynatmaya başlık geçişi | Adım-1 senaryosu uygulama içinde |
| 6 | Slint ekranları + kütüphane/devam et | Elle uçtan uca |
| 7 | AppContainer sandbox (yayın kapısı) | Eklenti ev dizini/loopback erişemiyor; çökerse uygulama düşmüyor |
| 8 | TR çeviri onayı + varsayılan | Gerçek altyazıyla |

Öncelik: adım 1 ve 2 birbirinden bağımsızdır ama ikisi de B2/B3'e takılır; **adım 1 sonucu (uyumluluk + RSS) projenin devam kararını belirler.** Başarısızsa yedek: CS3D worker'ını ayırmak (aynı stdio deseni).

## 9. Not
Bu inceleme sırasında Vayou dizininde `rustc` çalıştırıldı; `rust-toolchain.toml` nedeniyle rustup **1.98.0 toolchain'ini otomatik kurdu** (kullanıcı düzeyi, `~/.rustup`). Referans dosyaları değiştirilmedi (kurulum referans dışında).

---

## 10. Uygulama aşaması — ölçümler (2026-12-03)
Kullanıcı onayı: JDK 17+, libmpv, FFmpeg kurulumu; referans geliştiricilerinden kullanım izni (Rust Edition izni hâlâ `docs/PERMISSIONS.md`'ye yazılacak — **B1 açık**). Çalışma alanı `.work/` (git dışı); referanslar değişmedi.

### 10.1 Kurulanlar (güvenilir kaynak, hash)
| Bileşen | Sürüm / kaynak | Doğrulama |
|---|---|---|
| JDK | Temurin 21.0.13.1 (winget `EclipseAdoptium.Temurin.21.JDK`) | winget installer hash doğrulaması |
| FFmpeg | Gyan.FFmpeg 9.1 full (winget) | winget hash; `ffmpeg.exe` SHA-256 `3ab4a9c4…63b2cf` |
| libmpv | shinchiro/mpv-winbuild-cmake `20261111` (`mpv-dev-x86_64`, git bcde6b93cc) | SHA-256 `273c079b…938452`, GitHub API `digest` ile eşleşti |
| Nitrate | `references/nitrate` @ `566fa8c` (shallow), MIT, © 2026 rennerdo30 | `references.md`'ye eklenecek |

Lisans notu: Gyan "full" derlemesi GPL bileşenler içerir; shinchiro libmpv derlemesinin lisansı (LGPL/GPL) dağıtım öncesi belgelenmeli (**B3/B5 açık**). Proje GPL-3.0 olduğundan çakışma beklenmiyor, doğrulanmadı.

### 10.2 SkyStream motoru (spike-1) — kısmi
Yöntem: `java -cp assets/engine/* dev.akash.cs3engine.jvm.MainKt --stdio <dataDir>`, JSON satır protokolü, Python sürücü (repo dışı), referans jar'ları olduğu gibi.
| Ölçüm | Sonuç |
|---|---|
| Soğuk başlatma (süreç → `hello` yanıtı) | **0,79 s** |
| RSS, `hello` sonrası | **115 MB** |
| `loadPlugin` (SkyStreamTest.cs3, 2 provider) | 0,36 s; RSS **147 MB** |
| RSS, istek sonrası | 128 MB |
| `providers` | <10 ms |
| Protokol | `hello`, `loadPlugin`, `providers`, `search` çalıştı; ağ olmayan fixture olduğundan `search` boş döndü (5 s zaman aşımı, `*.invalid` ana adres) |
| Java bayrağı | Yalnız `-cp`; bytecode doğrulaması açık |
**Henüz kanıtlanmayan:** gerçek `.cs3` ile arama/detay/`loadLinks`. Fixture protokolü ve DEX→JVM yüklemesini doğruluyor, uyumluluğu değil. **B7 açık.** CS3D değerlendirmesi yalnızca gerçek eklentilerle başarısızlık görülürse yapılacak.
Gerekli girdi: kullanımına yetkili olunan **repo URL'si/kısa kodu** (aşağıya bak).

### 10.3 Vayou (spike-2) — derlendi, oynatma doğrulandı
- `cargo build --release`: **başarılı, 4 dk 09 sn**, 399 crate, uyarı/hata yok (Rust 1.98.0, MSVC Build Tools 2022 mevcut). Referanslar yerine `.work/vayou` kopyasında derlendi.
- Test girdisi: ffmpeg ile üretilmiş 1080p60 H.264 + AAC 192k, 60 sn (`testsrc2`; gerçek içerik değil).
- 25 sn oynatma (`VAYOU_LOG=debug`): `decoder in use: d3d11va`, `vo=gpu-next`, 1920×1080@60, **dropped=0**, delayed=4 (ilk 5 sn'den sonra 2→4; 240 Hz ekranda).
- Kaynak (Vayou süreci, 5–25 sn): Working Set **321 MB**, Private **681 MB**, CPU ≈ **%13,9 tek çekirdek**.
- **Doğrulanmadı:** ses çıkışı, altyazı, equalizer, tam ekran, çeviri, 4K/HDR, GPU/VRAM kullanımı (GUI/ses insan gözlemi ya da ek araç gerektirir). Bellek rakamları tek koşu, tek dosya.

### 10.4 Nitrate ↔ Vayou (yalnızca statik karşılaştırma; ölçüm yok)
| Konu | Vayou | Nitrate (`d3d.rs` 537 sat., `render.rs` 112 sat., ADR 0001) |
|---|---|---|
| Render | mpv kendi penceresine `wid` ile çizer (`gpu-next`, d3d11); Slint owned overlay, per-pixel alpha | Kendi D3D11 cihazı + **flip-model swap chain** (`FLIP_DISCARD`, `B8G8R8A8_UNORM`); mpv **render API (D3D11)** ile back buffer'a çizer; UI katmanları aynı pencerede |
| Zero-copy | d3d11va, mpv'nin kendi yolu | d3d11va aynı cihazda, mpv doku sahibi uygulama |
| Thread modeli | Slint olay döngüsü + mpv | Tek render thread, UI yalnız istek yollar |
| Boştayken | Yalnız UI değişince yeniden çizim (README iddiası) | "Paused: 0 present" hedefi (SPEC); ADR: 3 present / 3 sn idle |
| HDR | mpv `gpu-next` yolu (test edilmedi) | Swap chain 8-bit BGRA; HDR kapısı **henüz kaydedilmemiş** (ADR "still to record") |
| Kanıt | Bizim ölçümümüz (10.3) | Tek ölçüm: 1080p30 H.264, RX 9070 XT, 0 drop; 4K/HDR/RDP/CPU karşılaştırması yok |
| UI | **Slint** | Kendi `nitrate-ui` katman sistemi |
**Değerlendirme:** Nitrate'in render yolu kendi UI katmanına bağlı; Vayou'ya almak Slint pencere mimarisini (`win/windows.rs` 1262 sat.) değiştirmeyi ve ikinci bir video yolu yazmayı gerektirir — "iki video motoru / yeniden yazım" yasağına girer. Ölçülmüş üstünlük kanıtı da yok (belgede tek 1080p30 ölçümü). **Karar:** Vayou korunur; geçiş yapılmaz. Yalnızca fikir seviyesinde izlenecek: mpv `render_context_report_swap` ile kare zamanlaması bilgisi, tek-thread render. Gerçek karşılaştırma için aynı libmpv + aynı klip + dropped/CPU/GPU/RSS ölçümü gerekir; bu aşamada **ertelendi** (öncelik: motor + oynatıcı doğrulaması). Ölçülmemiş hiçbir Nitrate avantajı kabul edilmedi.

### 10.5 Açık işler (sıra)
1. **Gerçek eklenti testi** — yetkili repo bilgisi bekleniyor; spike-1 `search → load → loadLinks → mpv ile oynat` ile tamamlanacak. Başarısızsa CS3D worker.
2. Vayou'da ses/altyazı/EQ/tam ekran/çeviri için elle doğrulama (kullanıcı gözlemi).
3. Çeviri onayı: Google uç noktalarına altyazı gönderimi **varsayılan kapalı + açık kullanıcı onayı**; Vayou'daki mevcut davranışın (onaysız çağrı) kapsamı `translate_job.rs`/`bridge/subtitle.rs`'te kontrol edilecek.
4. Plan §8 adım 3+ (kök crate, updater kapatma, catalog, engine_host, sandbox) — spike sonuçları olumlu çıkınca.
5. Geçici WebView (Cloudflare): yalnız ayrı bileşen, ana arayüz WebView'siz; B6 ihtiyaç doğunca.

---

## 11. Güncel teknik kararlar (2026-12-03)
- **İzin:** `docs/PERMISSIONS.md` oluşturuldu (kullanıcı beyanı; kanıtlar kullanıcıda). **B1 kapandı** — kapsam yalnızca beyan kadar; değişiklik/yeniden dağıtım lisansı doğrulanmadı. Kopyalanan her parça `THIRD_PARTY.md`'ye.
- **Motor:** SkyStream birincil aday; CS3D yalnızca uyumluluk/güvenlik gerekçesiyle.
- **Temel:** Vayou (uygulama + oynatıcı). **Backend:** Rust Edition `models`/`database`/`plugins` alınır (§3; TLS düzeltmeli, değişiklikler `THIRD_PARTY.md`'de işaretli); `engine.rs`/`providers/` motor protokolü farklı olduğundan alınmaz.
- **Nitrate:** yalnızca performans referansı; ikinci oynatıcı/render motoru yok.
- **Bellek:** Vayou 321 MB WS / 681 MB Private (§10.3) nedenleri **ileride ölçülecek** (mpv cache/demuxer, shader cache, GPU sürücü, Slint/femtovg, ffmpeg sidecar ayrımı). Ölçmeden kalite/buffer düşürülmez.
- **Çeviri:** üçüncü tarafa altyazı gönderimi açık kullanıcı onayına bağlı; varsayılan kapalı.
- **Sıradaki:** kullanıcı repo adresini verince gerçek eklenti testi (§10.5-1).

---

## 12. AppContainer başlatıcı ve eklenti testi (2026-12-03)

### 12.1 `ac-launch` (`.work/aclaunch`, Rust, ~170 satır, GPL-3.0; CS3D `AppContainerLauncher.kt` @155543e portu)
`ac-launch [--ro P]... [--rw P]... [--mem-mb N] [--env K=V]... -- prog args...` — AppContainer profili + `internetClient`, yalnızca verilen yollara ACL, Job Object (KILL_ON_JOB_CLOSE, ActiveProcessLimit=1, bellek sınırı, UI kısıtı), mitigation policy, minimal ortam, yalnızca stdin/stdout/stderr devri. Yeni bağımlılık: yalnızca `windows` crate. `SandboxRules.kt` incelenmedi (gerek duyulmadı).
**Fail-closed:** profil/ACL/CreateProcess hatasında çıkış kodu 2/3/4, sandbox'sız çalıştırma yolu yok. Tek geri dönüş: mitigation policy düşer (AppContainer korunur, stderr'e uyarı basılır; CS3D ile aynı). Test: var olmayan program → exit 4; var olmayan `--ro` → exit 3; argümansız → exit 2.

### 12.2 İzolasyon testi (Probe.java, aynı JVM, kontrol vs sandbox)
| Eylem | Sandbox'sız | Sandbox |
|---|---|---|
| Ev dizininde dosya okuma | izinli | **reddedildi** |
| `--ro` dizine yazma | izinli | **reddedildi** |
| Alt süreç başlatma | izinli | **reddedildi** |
| Loopback (127.0.0.1:8765) | izinli | **reddedildi** |
| `--ro` okuma / `--rw` yazma | izinli | izinli |
| HTTPS (internet) | izinli | izinli |
Not: ağ yalnızca "internet var/yok"; alan adı süzmesi yok (AppContainer sınırı). Eklenti, internetteki herhangi bir uca bağlanabilir.

### 12.3 Ek yük (SkyStream motoru, JDK 21, 3'er koşu, YouTube.cs3)
| Ölçüt | Sandbox'sız | Sandbox |
|---|---|---|
| `hello` soğuk başlangıç | 0,61–0,66 s | 0,63–0,68 s (+~0,02 s) |
| WS (hello sonrası) | 115–116 MB | 114–115 MB |
| Uç WS / Private | 192–197 / 232–235 MB | 179–183 / 224–229 MB |
| CPU (toplam) | 4,03–4,25 s | 3,36–3,66 s |
| search / load / loadLinks | 0,67–0,70 / 0,59–0,63 / 1,74–1,86 s | 0,63–0,69 / 0,66–0,92 / 1,65–1,86 s |
Sandbox ek yükü ölçülebilir değil. Sandbox koşusunda ek olarak `-XX:-UsePerfData` ve `java.io.tmpdir` kullanıldığından düşük bellek/CPU'yu sandbox'a yazmıyorum (karıştırıcı faktör).

### 12.4 Eklenti uyumluluğu (sandbox içinde)
| Adım | Sonuç |
|---|---|
| Eklenti yükleme (YouTube.cs3, v6) | OK, 0,18–0,32 s |
| `search` ("Big Buck Bunny", Blender Foundation) | OK, ~0,7 s |
| `load` (detay) | OK, 0,6–0,9 s; tek öğe (dizi/sezon yok: tür `Others`) |
| `loadLinks` | OK, ~1,7 s; 14 doğrudan URL (H.264/VP9, 144p–2160p), `headers` boş, `subtitles` boş |
| libmpv ile oynatım (1080p60 H.264, vo=null) | OK, ilk kare 0,21 s, 60 fps, 0 düşen kare |
Vayou GUI'si üzerinden devir **denenmedi** (Vayou'da URL girişi/engine köprüsü henüz yok; §8 adım 3+). Aynı libmpv ile doğrudan oynatım doğrulandı; GPU yolu (`gpu-next`+d3d11va) §10.3'te Vayou ile yerel dosya için ölçülmüştü, bu testte vo=null olduğu için `hwdec-current=no`.
**Kapsam dışı kalan:** repo ekleme (`setRepositories`) ve sezon/bölüm listeleme — YouTube bu ikisini kullanmıyor; bölüm/altyazı testi için dizi/film türünde, yetkili eklenti gerekir.

### 12.5 Açık
- Yetkili 2 eklenti daha (dizi/film + altyazı döndüren) kullanıcıdan bekleniyor; yetkisi doğrulanmayan scraper eklentileri çalıştırılmadı.
- `.work/` git dışında; başlatıcı kök crate'e (`crates/ac-launch` benzeri) taşınacak (yapı kararı, onay sonrası).
- Sandbox'ta alan adı süzmesi yok; ek ağ kısıtı gerekirse ayrı karar (WFP/proxy) — şimdilik eklenecek değil.

## 13. İlk entegre sürüm (2026-12-03)

Akış: Ctrl+K → Katalog → repo ekle → eklenti seç (indir+sha256) → arama → detay → sezon/bölüm → mpv'ye URL + HTTP başlıkları + referer + altyazı. Motor yalnızca `ac-launch` üzerinden başlar (fail-closed; tek geri düşüş mitigation policy'sizdir, stderr'e yazılır ve panelde uyarı çıkar). JVM ilk çağrıda başlar, 120 sn boşta kapanır.

Ölçümler (yerel repo, gerçek `YouTube.cs3`, gerçek motor, sandbox içinde): repo ekle ~0,5 s · eklenti yükle 1,0 s · arama 0,9 s · detay 0,9 s · bağlantı+oynat 1,7 s. mpv: d3d11va, VP9 3840x2160@60, 0 düşen kare. Eklenti yalnızca görüntü akışı verdiği için ses yok.

Kontrollü test (stub motor, sandbox içinde; **gerçek üçüncü taraf eklenti uyumluluğu değildir**): 2 sezon, sezon 2 bölüm seçimi, 1080p60 H.264 + AAC + tr altyazı, d3d11va, 0 düşen kare; `X-Test-Token` ve Referer hem video hem altyazı isteğinde sunucuya ulaştı.

Kalan engeller: gerçek dizi eklentileriyle test yok; uzak repo (TLS) ile ekleme denenmedi; mitigation geri düşüşünün gerçek makinede tetiklenip tetiklenmediği yalnızca log/panelden izlenir; katalog paneli görsel tasarım geçişi yapılmadı; JDK 17+ ayrı kurulum gerektirir (paketleme yok); `.cs3` altyazı başlıkları ayrı iletilmiyor (video başlıkları kullanılıyor); iOS yok.


## 14. Hata: `Detay alınamadı: java.lang.StackOverflowError` (Dizilla) — 2026-12-03

- **Tekrar üretim:** gerçek `Dizilla.cs3`, `ac-launch` sandbox içinde, `load` → yanıt `StackOverflowError`; motor izi yalnızca üst 12 kareyi verir (hepsi `java.util.regex.Pattern$Loop/GroupTail/Branch`).
- **Kök neden:** eklenti deseni `self\.__next_f\.push\(\[1,\s*"((?:[^"\]|\.)*)"]\)` (Next.js veri parçası). `java.util.regex` grup döngüsünün her turu için özyineleme yapar; Android (ICU) yapmaz. Derinlik girdi uzunluğuyla doğrusal: sayfada 36 KB'lık parça var, JVM'de 1/4 MB yığında bile, 16 MB'ta bile taşıyor, 64 MB gerekiyor. Yani CS3D'nin `-Xss4m` ayarı bu eklenti için de yetmezdi; yığın büyütmek çözüm değil. Eklenti, veri serileştirme, motor köprüsü ve SkyStream katmanı hatalı değil: Android'e özgü regex davranışı JVM'de yok.
- **Düzeltme:** `tools/compat-agent` (javaagent, `engine/kasmayanstream-compat.jar`): eklenti ve Kotlin kütüphane sınıflarındaki `Pattern.compile` çağrılarını `RegexRewrite.compile`'a yönlendirir. Yalnızca eşdeğerliği kanıtlanabilen `(?:A|B)*` döngülerini (alternatifler tek zorunlu karakterle başlar, sabit genişlik, ilk karakter kümeleri ayrık, döngüden sonraki zorunlu atom da bu kümelerle ayrık) possessive yapar; diğer her desen aynen kalır. JDK sınıfları ve bayraklı (CASE_INSENSITIVE vb.) desenler dokunulmaz. Motor agent olmadan başlamaz. Yığın boyutu, sandbox ve doğrulamalar değişmedi.
- **Doğrulama:** `tools/build-compat-agent.ps1 -Test`: agent kapalıyken 300 KB'lık parça testleri başarısız (hata yeniden üretilir), açıkken geçer; 115 bin rastgele girdide özgün ve yeniden yazılmış desen aynı eşleşmeleri verir; güvensiz desenler değişmez. Gerçek eklentiyle `load` bölüm listesini döndürür; agent'sız 1 GB yığınla alınan sonuçla aynı. YouTube eklentisiyle uygulama içi akış bozulmadı.
- **Sınır:** `String.replaceAll/split/matches` gibi JDK içi regex çağrıları yönlendirilmez (eklentiler bunları da kullanabilir).

## 15. Hata: `Bağlantı alınamadı: oynatılabilir bağlantı yok` (DiziBox) — 2026-12-03

- **Tekrar üretim:** gerçek `DiziBox.cs3`, `ac-launch` sandbox içinde: `loadLinks` → `completed:true, links:[]`. Motor boş döndürüyordu; Rust köprüsü (`spec_from_links`) geçerli bağlantıyı kaybetmiyordu. Dizilla'da bağlantılar (M3U8) dönüyor; oradaki seyrek boş yanıtlar istek yoğunluğunda upstream zaman aşımı (düzeltme kapsamı dışı).
- **Kök neden:** DiziBox → `moly.php` → `vidmoly.biz`. Vidmoly artık `sources: [{ file: 'https://…/master.m3u8…' }]` (tek tırnaklı JS değişmezi) sunuyor, UA'dan bağımsız. CloudStream kütüphanesinin `JwPlayerHelper.extractStreamLinks` → `tryParseJson` yolu önce kotlinx'i (katı, `SerializationException`), sonra Jackson `mapper`'ı dener; ikisi de tek tırnağı reddeder (`ALLOW_SINGLE_QUOTES` kapalı, referans kütüphanede de öyle) → `null` → boş liste. Köprü, eklenti API'si, callback davranışı ve SkyStream katmanı hatasız. Diğer DiziBox kaynağı (ok.ru) "Video not found" döner: upstream, bu düzeltmeyle ilgisiz.
- **Düzeltme:** agent, `MainAPIKt.<clinit>` içinde `mapper` saklanmadan önce `JsonCompat.lenient`'i çağırır (yalnızca Jackson yedeğinde `ALLOW_SINGLE_QUOTES`). Çift tırnaklı/katı JSON davranışı aynı; sandbox, TLS ve regex düzeltmesi değişmedi.
- **Doğrulama:** `tools/build-compat-agent.ps1 -Test` (`JsonCompatTest`): gerçek `JwPlayerHelper` ile Vidmoly biçimli fixture — agent kapalıyken başarısız, açıkken geçer; çift tırnak, katı JSON, bozuk değişmez beklenen sonuçları verir. Sandbox'ta gerçek DiziBox: 4 bölümde 2–3 M3U8. Release EXE demo: DiziBox → Vidmoly → mpv, `d3d11va`, H.264 1600×900, zaman ilerliyor.
