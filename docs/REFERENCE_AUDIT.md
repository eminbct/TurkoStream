# Referans Denetimi — Aşama 1

Tarih: 2026-12-03. Kaynak: `references/` (shallow klonlar, commit'ler `references.md`'de).
Yöntem: manifest, lisans, dosya ağacı ve hedefli arama. **Hiçbir referans derlenmedi veya çalıştırılmadı**; aşağıdaki "çalışır" ifadeleri kodun/belgenin iddiasıdır, doğrulanmamıştır.

---

## 1. Referans bileşenler

| Repo | Lisans | Teknoloji | KasmayanStream için değeri |
|---|---|---|---|
| `cloudstream` (upstream) | GPL-3.0 | Kotlin/Android | Eklenti API'si (`library/`), repo/eklenti formatı. `desktopApp` yalnızca 61 satırlık iskelet. |
| `Cloudstream-Desktop-App` ("Rust Edition") | **YOK** | Tauri 2 + React + Rust + harici JVM | Yalnızca davranış gözlemi. Kod alınamaz. |
| `cs3d` | GPL-3.0 | Kotlin/Compose Desktop + JVM + libmpv (JNA) | Windows'ta en olgun `.cs3` çalıştırıcı + AppContainer sandbox. |
| `vayou-slint` | **MIT** | Rust + Slint + libmpv (dlopen) | WebView'siz native UI + GPU video + altyazı çevirisi. Doğrudan alınabilir. |
| `skystream` | GPL-3.0 | Flutter + Kotlin engine | Taşınabilir headless `.cs3` motoru (masaüstü sidecar + iOS gömülü JVM). |

### 1.1 Rust Edition (`references/Cloudstream-Desktop-App`)
- Rust: `src-tauri/src/` ≈ 8.1k satır. Modüller: `plugins.rs` (repo çekme, `.cs3` zip indirme/listeleme), `database.rs` (rusqlite), `proxy.rs` (axum HLS proxy), `player.rs` (libmpv2 crate, `wid` gömme), `downloader.rs`, `providers/` (yerleşik Rust scraper'lar).
- **`.cs3` yürütme Rust'ta değil:** `engine.rs` `java -Xmx512m -jar engine.jar --port …` başlatır (`engine.rs:38-80`). `engine.jar` ve kaynağı repoda **yok**; yalnızca `stubs/` altında Android sınıf taslakları var. README'deki "no JVM overhead" iddiası kodla çelişiyor. Kaynaktan `.cs3` çalıştırılamaz.
- Güvenlik bulguları:
  - `downloader.rs:129` — `danger_accept_invalid_certs(true)` (TLS doğrulaması kapalı). **Yüksek.**
  - `proxy.rs:44-47` — 127.0.0.1 proxy'si `CorsLayer allow_origin(Any)`, token yok: herhangi bir web sayfası proxy'yi açık röle/SSRF olarak kullanabilir. **Yüksek.**
  - `tauri.conf.json:28` — `"csp": null`. **Orta.**
  - `engine.rs:279-291` — portu dinleyen *herhangi* bir süreci `taskkill /F` ile öldürür. **Orta.**
  - `engine.rs:110,236` — geliştiricinin yerel yolları (`d:\Poject\…`) sabit kodlu. Düşük.
  - `build.rs` — repoya gömülü `libmpv-2_x64.zip`'i kaynağı belirsiz biçimde açar (tedarik zinciri). Orta.
- Sonuç: **kullanılmayacak.** Lisans yok + motor eksik + güvenlik açıkları.

### 1.2 CS3D (`references/cs3d`)
- Modüller (`settings.gradle.kts`): `library` (upstream eklenti API'si, JVM derlemesi), `android` (Android API'lerinin masaüstü implementasyonu), `shared`, `app`. Upstream commit: `UPSTREAM_COMMIT`. ~1020 `.kt` dosyası.
- `.cs3` yükleme: DEX → JVM bayt kodu `dex2jar 2.4.38` (`gradle/libs.versions.toml:13,54`), `dalvik.system.PathClassLoader` masaüstü implementasyonu (`app/.../plugins/PluginManager.kt:720`).
- İzolasyon: `app/src/main/kotlin/com/lagradost/desktop/isolate/` — `AppContainerLauncher.kt`, `IsolatedHost.kt`, `ExtensionWorker.kt`, `RpcPeer.kt`. Eklentiler ayrı JVM'de, AppContainer + job object içinde, stdin/stdout RPC ile (`ExtensionWorker.kt` başlığı, `SECURITY.md §4`). Worker JVM `-Xmx768m`, ölçülmüş bellek yorumu ~430 MB (`IsolatedHost.kt:207-210`).
- Cloudflare: gizli WebView2 tarayıcısı (`android/.../runtime/web/wv2/`, `app/native/windows-x64/WebView2Loader.dll`).
- Oynatıcı: `app/.../desktop/player/` — `MpvPlayer.kt` (wid), `HlsProxy.kt`, `DashProxy.kt`, `ClearKeyLicense.kt`, `SubtitleTranslate.kt`, `Upscaling.kt`. libmpv derleme betiği `tools/libmpv/build.sh`.
- TLS: `net/AiaTrust.kt` doğrulamayı kapatmıyor, yalnızca AIA ile eksik zinciri tamamlayıp yeniden doğruluyor. Uygun.
- **Bağımsız çalıştırma:** Worker headless tasarlanmış ama sınıf yolu `app` + `android` + `library` modüllerine bağlı; Compose uygulamasından ayrı paketlenmiş bir ürün değil. Ayırmak mümkün ancak Gradle düzeyinde iş ve GPL kodu değişikliği gerektirir. Doğrulanmadı.

### 1.3 Vayou Slint (`references/vayou-slint`)
- `Cargo.toml`: slint ~1.16 (winit + femtovg), libloading (libmpv çalışma anında yüklenir, link yok), reqwest **rustls**, minisign-verify (imzalı güncelleme), tokio, rfd. ~11.8k satır.
- Windows render (`README.md` "How it embeds mpv", `src/win/windows.rs`): mpv host pencerenin child'ına `wid` ile `vo=gpu-next,gpu` + `d3d11va` zero-copy çizer; Slint penceresi *owned* top-level olarak üstte per-pixel alpha ile kompozit edilir ve yalnızca UI değişince yeniden çizilir. Kareler CPU'ya taşınmaz. Hedeflerle birebir uyumlu.
- `src/mpv/player.rs:24,80-133`: `hwdec=auto-safe`, `gpu-shader-cache`, `video-sync=display-resample` + `interpolation` + `tscale=oversample`. `ao` ayarlanmıyor (mpv varsayılanı Windows'ta WASAPI).
- Unix: `src/video_render.rs` — render API + GL underlay (Windows için gerekmez).
- Altyazı çevirisi: `src/translate_job.rs` (iş planlama/önbellek), `src/services/translate.rs` — **resmi olmayan Google uç noktaları** (`clients5.google.com/translate_a/t`, `gtx`). ToS/rate-limit riski ve altyazı metni üçüncü tarafa gider. `src/services/subtitle_extract.rs` gömülü altyazıyı **harici `ffmpeg.exe`** ile çıkarır.
- Ek: `src/services/opensubtitles.rs`, `src/update.rs` (minisign), `src/keybindings.rs`.
- Eksik: katalog/kütüphane UI, eklenti, ağ başlığı yönetimi. Vayou bir yerel dosya oynatıcısı.
- Not: repoda `data/cauri.db*` (SQLite + WAL) commit'lenmiş; içerik incelenmedi, kullanılmayacak.

### 1.4 SkyStream (`references/skystream`)
- `packages/cs3_engine/pubspec.yaml`: "in-process on Android, **embedded OpenJDK Zero on iOS**, a Java sidecar on desktop."
- Motor: `packages/cs3_engine/engine/` — `engine-core`, `engine-jvm` (dex2jar: `engine-jvm/.../Dex2Jar.kt`, `dex-translator 2.4.38`), `android-stubs`, `app-shims`, `framework-gen`. Masaüstü: `lib/cs3_engine.dart:243-299` — `java` süreci, stdin/stdout protokolü.
- `flutter_js_ng`: SkyStream'in **kendi JS eklentileri** için; `.cs3` ile ilgisi yok.

---

## 2. iOS uyumluluğunun gerçek durumu (SkyStream)

| İddia (README) | Kaynak kodda |
|---|---|
| "CloudStream .cs3 on iOS" | Doğru yaklaşım mevcut: `ios/Frameworks/OpenJDKRuntime.xcframework` (81 MB), `ios/Classes/Cs3EnginePlugin.m:96-131` `JNI_CreateJavaVM`, `-Xmx512m`, SerialGC. |
| JIT? | **Yok.** OpenJDK Mobile **Zero** yorumlayıcı (`tool/ios/build_openjdk.sh`). Yama `cs3-ios-zero-rw-code-cache.patch`: code cache RW, RWX sayfa yok. |
| Harici sunucu? | **Yok.** DEX→JAR dönüşümü cihazda dex2jar ile (`Dex2Jar.kt:91` iOS yığın notu). Uzak dönüştürme URL'si bulunmadı. |
| Dinamik kod | **Var:** indirilen eklenti bayt kodu çalışma anında yorumlanıyor. App Store kuralı 2.5.2 ile uyumsuz → yalnızca sideload (`README.md:82,161` "Sideloading required", imzasız IPA). |
| Kaynak | VM, Mangatan'ın `embedded-openjdk-ios13-v16` sürümüne sabitlenmiş; `lib/modules` aynı commit'ten gelmeli. |

Sonuç: iOS'ta `.cs3` **teknik olarak** sideload ile mümkün, App Store'da değil. Performans (yorumlayıcı JVM + cihazda dex2jar) ölçülmedi. KasmayanStream iOS hedefi = sideload/AltStore dağıtımı varsayılmalı.

---

## 3. Mevcut akış: kısa koddan oynatmaya

1. **Kısa kod çözme** (upstream `app/.../plugins/RepositoryManager.kt:132-158`): `https://` olduğu gibi; `cloudstreamrepo://` / `https://cs.repo/` öneki kaldırılır; `^[a-zA-Z0-9!_-]+$` → `https://cutt.ly/<kod>` (veya `!` ile `https://py.md/<kod>`) yönlendirmesiz istek, `Location` başlığı repo URL'sidir.
2. `repo.json` → `pluginLists` → `plugins.json` (`SitePlugin`: `url`, `version`, `apiVersion`, `internalName`…).
3. `.cs3` indir (zip: `classes.dex` + `manifest.json`).
4. Yükle: Android `PathClassLoader`; masaüstü/iOS dex2jar → JVM ClassLoader. `Plugin.load()` → `MainAPI` kaydı.
5. `search()` → `load()` → `loadLinks()` (+ `ExtractorApi`'ler) → `ExtractorLink` (URL, başlıklar, referer, tür HLS/DASH/MP4, altyazılar).
6. Oynatıcı başlıklarla URL'yi açar (mpv `http-header-fields`, `referrer`, `user-agent`; gerekirse yerel proxy).

---

## 4. Lisans ve güvenlik engelleri

- **Rust Edition: lisans yok → hiçbir kod kopyalanamaz/çevrilemez.**
- **`.cs3` çalıştırmak, GPL-3.0 upstream `library` kodunu çalıştırmayı zorunlu kılar** (eklentiler ona derlenmiş). Motor bileşeni her seçenekte GPL'dir.
  - Seçenek G1: KasmayanStream tamamen **GPL-3.0** → CS3D/SkyStream kodu uyarlanabilir, risk yok. Vayou (MIT) GPL ile uyumlu.
  - Seçenek G2: Rust çekirdek MIT/Apache, motor ayrı GPL süreç (stdio IPC) → "aggregation" savunusu gri alan.
  - **Karar kullanıcıya ait. Öneri: G1.**
- libmpv/FFmpeg: hangi derlemenin (LGPL/GPL) dağıtılacağı belgelenmeli; Vayou ve CS3D'nin DLL kaynağı doğrulanmadı.
- Google çeviri uç noktaları (Vayou): resmi değil; ToS + gizlilik. Sağlayıcı değiştirilebilir olmalı, kullanıcı onayı ile.
- JVM worker güvenliği: CS3D'nin AppContainer + job object modeli referans alınmalı. SkyStream masaüstü sidecar'ında sandbox yok.
- Cloudflare çözümü bir tarayıcı motoru gerektirir (CS3D: WebView2, SkyStream: `challenge_browser`). "WebView yok" kuralı UI için; eklenti için talep üzerine açılan ayrı WebView2 penceresi **kullanıcı kararı** gerektirir.

---

## 5. Doğrudan kullanılabilecek sistemler

| Kaynak | Dosyalar | Kullanım |
|---|---|---|
| Vayou (MIT) | `src/mpv/{ffi,player,events,types}.rs` | libmpv dlopen sarmalayıcısı — doğrudan, telif notu korunarak. |
| Vayou (MIT) | `src/win/windows.rs` | mpv child + Slint owned overlay — doğrudan. |
| Vayou (MIT) | `src/translate_job.rs`, `src/services/translate.rs` | Çeviri iş akışı — uyarla (sağlayıcı soyutlaması, TR varsayılan). |
| Vayou (MIT) | `src/services/opensubtitles.rs`, `src/update.rs`, `src/keybindings.rs`, `src/services/tracks.rs` | Uyarla. |
| Vayou (MIT) | `src/services/subtitle_extract.rs` | Uyarla; mümkünse harici ffmpeg yerine mpv track okuma (spike). |
| SkyStream (GPL, G1 ise) | `packages/cs3_engine/engine/**` | `.cs3` motoru — jar olarak **değiştirmeden** kullan (Windows sidecar + iOS). |
| SkyStream (GPL, G1 ise) | `packages/cs3_engine/tool/ios/*`, `ios/Classes/Cs3EnginePlugin.m` | iOS gömülü JVM — aşama 2'de. |
| CS3D (GPL, G1 ise) | `isolate/AppContainerLauncher.kt`, `sandbox/SandboxRules.kt` | Sandbox mantığı — Rust'a uyarla (`windows` crate). |
| CS3D (GPL, G1 ise) | `player/HlsProxy.kt`, `DashProxy.kt`, `ClearKeyLicense.kt` | Yalnızca mpv başlıklarıyla oynamayan kaynaklar için ihtiyaç doğarsa. |
| CS3D (GPL) | `tools/libmpv/build.sh` | Yalın libmpv derleme reçetesi. |
| Upstream (GPL) | `RepositoryManager.kt:132-158` | Davranış belgesi; Rust'ta özgün olarak yazılır. |

## 6. Yeniden geliştirilecek sistemler (Rust)
- Uygulama kabuğu ve tüm katalog/arama/detay/bölüm UI'si (Slint) — Vayou'da yok.
- Repo kısa kod çözümü, `repo.json`/`plugins.json` ayrıştırma, `.cs3` indirme + bütünlük (rustls, yönlendirme sınırı).
- Motor süreç yöneticisi: tembel başlatma (yalnızca eklenti kullanılınca), boştayken kapatma, AppContainer + job object, stdio RPC (şema doğrulamalı, boyut sınırlı).
- Kütüphane: favoriler, geçmiş, devam et, sonraki bölüm (rusqlite).
- Ağ başlıklarını mpv'ye aktarma; gerekirse token'lı yerel proxy.
- Aşama 3+: hesap/senkronizasyon.

---

## 7. Seçeneklerin karşılaştırması

| | A: Vayou temel + SkyStream motoru (sidecar) | B: CS3D'yi temel al | C: Sıfırdan Rust çekirdek + kendi motoru |
|---|---|---|---|
| UI | Rust/Slint, WebView yok | Compose/Skia (JVM UI) | Rust/Slint |
| Rust oranı | Yüksek (UI, oynatıcı, depolama) | Çok düşük | En yüksek ama motor yine JVM |
| `.cs3` uyumluluğu | SkyStream düzeyi — **doğrulanmalı** | En olgun (Windows) | Yeniden yazmak gerekir → gerçekçi değil |
| JVM | Yalnızca eklenti çalışırken | UI dahil her zaman | Yine gerekir |
| iOS | Aynı motor jar'ı iOS'ta kullanılır | Yok | Yok |
| Maliyet | Orta | Düşük (ama hedeflerle çelişir) | Çok yüksek |

**Öneri: A.** Vayou'nun MIT Rust/Slint + libmpv katmanı üzerine Rust kabuk; `.cs3` için SkyStream `cs3_engine` jar'ı ayrı süreçte; sandbox modeli CS3D'den. SkyStream motoru uyumlulukta yetersiz kalırsa yedek: CS3D worker'ını ayırmak (aynı stdio deseni).

### Önerilen mimari (Windows)
```
kasmayanstream.exe (Rust, Slint UI)
 ├─ ui/            Slint (owned overlay penceresi)
 ├─ player/        libmpv (dlopen) → child HWND, gpu-next + d3d11va, WASAPI
 ├─ library/       rusqlite: favoriler, geçmiş, devam
 ├─ repos/         kısa kod → repo.json → .cs3 indirme (reqwest+rustls)
 ├─ subs/          OpenSubtitles + çeviri işleri (sağlayıcı seçilebilir)
 └─ engine_host/   tembel başlatılan JVM sidecar (jlink runtime)
        └─ AppContainer + Job Object, stdin/stdout JSON RPC
              cs3_engine jar + upstream library + dex2jar
```
iOS (sonra): Slint iOS veya native SwiftUI kabuk + aynı Rust çekirdek (staticlib) + gömülü OpenJDK Zero + mpv/AVPlayer. Sideload.

---

## 8. İlk çalışan Windows prototipine en kısa yol
1. **Lisans kararı** (G1/G2).
2. **Spike-1 motor:** SkyStream `engine/` Gradle derlemesi + jlink runtime; küçük bir Rust CLI ile stdio üzerinden: kısa kod → repo → 3 gerçek eklenti kur → `search/load/loadLinks`. Ölç: başarı oranı, JVM soğuk başlatma, RSS.
3. **Spike-2 oynatıcı:** Vayou'yu çatalla (MIT), Spike-1'den gelen URL'yi başlıklarıyla oynat; `hwdec-current`, düşen kare, HDR kontrolü.
4. Birleştir: Slint'te Repo ekle → Ara → Detay → Oynat; rusqlite ile devam et.
5. AppContainer sandbox (Spike-1 başarılıysa).
6. Türkçe altyazı çevirisi (Vayou iş akışı + sağlayıcı kararı).

## 9. Doğrulanması gereken teknik riskler
1. SkyStream motorunun gerçek eklentilerle uyumluluk oranı (CS3D'ye göre). **En büyük risk.**
2. JVM bellek/başlatma maliyeti (CS3D notu: worker ~430 MB). Tembel başlatma + boşta kapatma etkisi ölçülmeli.
3. JVM'in AppContainer içinde SkyStream motoruyla çalışması (CS3D yapıyor, SkyStream yapmıyor).
4. Cloudflare korumalı eklentiler için tarayıcı ihtiyacı vs. "WebView yok" kuralı.
5. Slint owned overlay: tam ekran, HDR geçişi, çoklu monitör, DPI, titreme (Vayou'da ölçülmüş iddia, bizde doğrulanmadı).
6. mpv'nin eklenti başlıklarıyla doğrudan oynatma oranı; proxy gerekliliği (DASH/ClearKey).
7. libmpv/FFmpeg DLL kaynağı ve LGPL/GPL dağıtım yükümlülükleri.
8. Çeviri sağlayıcısının ToS, kota, gizlilik.
9. iOS: Zero yorumlayıcı performansı, 81 MB+ boyut, sideload zorunluluğu, Slint iOS olgunluğu, iOS'ta libmpv.
10. Upstream API sürüm kayması (`apiVersion`) — motorun takip ettiği upstream commit'i sabitlenmeli.
