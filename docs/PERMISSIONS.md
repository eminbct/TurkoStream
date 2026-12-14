# İzin Kaydı

Bu dosya, referans projelerin kaynak kodlarının KasmayanStream'de kullanımına dair **kullanıcı beyanını** kaydeder. İzin kanıtları (yazışmalar vb.) kullanıcı tarafından ayrıca saklanır ve bu repoya dahil değildir. Kanıtlar bu dosyayı yazan tarafça görülmemiştir.

## Beyan
- Kaydeden: KasmayanStream sahibi (git kullanıcısı `eminbaritci`).
- Kayıt tarihi: 2026-12-03.
- Beyan: Rust Edition (`references/Cloudstream-Desktop-App`) ve diğer referans projelerin geliştiricileriyle iletişime geçildi; kaynak kodlarını **KasmayanStream projesinde kullanmaya izin verdikleri** bildirildi. KasmayanStream **ücretsiz ve açık kaynak** olarak yayımlanacaktır.
- Bu beyan önceki mesajlarda (2026-12-03, oturum içi) da tekrarlandı; Rust Edition için iznin ayrıca belgeleneceği belirtildi.

## Kapsam (yalnızca mevcut beyana göre)
| Konu | Durum |
|---|---|
| KasmayanStream içinde kullanım | Beyan edildi |
| Ücretsiz, açık kaynak yayın | Beyan edildi (koşul/amaç olarak) |
| Kodu değiştirme (uyarlama) | **Beyanda açıkça belirtilmedi**; "kullanım" kapsamında varsayılmaz, kullanıcıdan netleştirilecek |
| Yeniden dağıtım ve lisans | **Belirtilmedi.** Hangi lisansla (ör. GPL-3.0) dağıtılabileceği, atıf şartları, geri alınabilirlik doğrulanmadı |
| İznin yazılı kanıtı | Kullanıcıda; bu repoda yok, doğrulanmadı |

Rust Edition reposunda lisans dosyası yoktur (`references.md`); bu kayıt bir lisans yerine geçmez, yalnızca beyanı belgeler. Kanıtlar eklendiğinde kapsam (değişiklik, yeniden dağıtım, lisans, atıf) buraya işlenir.

## Diğer referanslar
Lisansları `references.md`'dedir; izin beyanı bunların lisans yükümlülüklerini kaldırmaz.
| Proje | Lisans | Yükümlülük |
|---|---|---|
| vayou-slint | MIT | Telif ve lisans notunu koru |
| nitrate | MIT | Yalnızca performans referansı; kod alınmaz |
| skystream, cs3d, cloudstream | GPL-3.0 | Alınan kod GPL-3.0 koşullarına tabidir; kaynak ve değişiklikler açık |
| Cloudstream-Desktop-App | Lisans yok | Bu dosyadaki beyan |

## Uygulama kuralları
- Rust Edition'dan alınan her dosya/parça `THIRD_PARTY.md`'ye yazılır: kaynak yol, commit (`4ebc128`), alındığı tarih, yapılan değişiklik. Mevcut telif/atıf notları silinmez.
- Kapsamı belirsiz konularda (değişiklik, yeniden dağıtım lisansı) sahibine sorulur; varsayım yapılmaz.
- Güvenlik düzeltmeleri (ör. TLS doğrulamasını açmak) kopyalanan kod üzerinde yapılır ve `THIRD_PARTY.md`'de "değiştirildi" olarak belirtilir.
