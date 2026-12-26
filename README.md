# TurkoStream

Windows için hafif, yüksek kaliteli, tamamen yerel çalışan medya uygulaması. Arayüz Rust + [Slint](https://slint.dev) ile yazılmıştır; Electron, Chromium veya WebView kullanılmaz. Oynatma [libmpv](https://mpv.io) ile donanım hızlandırmalıdır.

## Özellikler

- CloudStream repo kısa kodları ve `.cs3` eklentileriyle uyumluluk (eklentiler ayrı süreçte, kum havuzunda çalışır)
- Donanım hızlandırmalı libmpv oynatıcı, kaliteli ölçekleme gölgelendiricileri
- Otomatik Türkçe altyazı çevirisi, altyazı eşitleme
- Ses/görüntü eşleştirme (Audio Fusion) ve hareket yumuşatma (2× kare ara değerleme: Open-SVPFlow veya isteğe bağlı RIFE)
- Favoriler, izleme geçmişi, sonraki bölüm, kaldığın yerden devam
- Uygulama içi güncelleme: yeni sürüm ana ekranda bildirilir (elle: Ayarlar → Hakkında)
- Telemetri yok; TLS doğrulaması her zaman açık

## Kurulum

[Releases](https://github.com/eminbct/TurkoStream/releases/latest) sayfasından `TurkoStream-<sürüm>-Setup.exe` dosyasını indirip çalıştırın. Gereksinim: Windows 11 x64.

## Derleme

```powershell
cargo build --release --bin TurkoStream
```

Kurulum paketi (Inno Setup gerekir): `tools\package-setup.ps1`

## Lisans ve atıflar

GPL-3.0 — bkz. [LICENSE](LICENSE). Kullanılan üçüncü taraf bileşenler, kaynakları ve lisansları [THIRD_PARTY.md](THIRD_PARTY.md) dosyasında listelenmiştir.
