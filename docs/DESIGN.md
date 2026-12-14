# M-S tasarım sistemi

Slint 1.19.1 ve femtovg için ortak değerler [Ts](../ui/ts.slint) içinde tanımlanır.

## Yüzeyler

Renkler sRGB, son iki hane varsa alfa değeridir. System, Windows uygulama temasını (`system-dark`) izler. `k` açıkta 0, koyuda 1 olur.

| Ts | Dark | Light |
| --- | --- | --- |
| canvas (bg) | #0e0f11 | #f4f3f0 |
| surface | #1b1d21 | #ffffff |
| glass | #17191dc2 | #fdfcfac4 |
| hairline (line) | #ffffff14 | #17161417 |
| scrim | #00000080 | #00000052 |

`low-effects` camı opaklaştırır. Odak halkası klavyeyle görünür kalır. Metin kontrastı hedefi en az 4,5:1.

## Tipografi ve ölçüler

Inter 4.1 (SIL OFL 1.1) gömülüdür. SF Pro Windows ile dağıtıma uygun değildir. Başlıkta Inter Display 24 px, gövdede Inter 14 px, ikincil metinde Inter 12 px kullanılır.

- Mantıksal 4/8 px ızgarada `space-N` değeri N × 4 px olur. Adımlar 4, 8, 12, 16, 20, 24 ve 32 px.
- Mevcut yarıçaplar korunur. `r-sm` 6, `r-card` 8, `r-md` 10, `r-lg` 14 px.
- CSS z-index yok. Poster büyürken kart araları en az 18 px, rafın üst ve alt iç boşlukları en az 12 px olmalı. femtovg mipmap üretmez. UI-1 aşamasında posterler CPU’da fiziksel piksele 1:1 çözülecek.
- Kaydırmada `content-y` ve `content-height` kullanılır. Üç HWND düzeninde pencere sürükleme `start_window_drag` ile kalır. `WindowMoveArea` kullanılmaz.

## Hareket

FAST 110 ms, BASE 180 ms (`med` takma adı), SLOW 300 ms. Basış 110 ms, hover 160 ms (kart 180 ms), seçim 220 ms, menü 240 ms, pencere 250 ms ve sayfa 280 ms. Windows’ta uygulamanın iki hareket anahtarı Slint bağlamını belirler. Sistem tercihi değiştirilmez. `reduce-motion` veya `low-effects` açıkken tüm Ts süreleri 0 ms, `glass-blur` 0 px olur.

| Amaç | Ts | Eğri |
| --- | --- | --- |
| Giriş | ease-enter | cubic-bezier(0.2,0.72,0.24,1) |
| Çıkış | ease-exit | cubic-bezier(0.4,0,0.8,0.55) |
| Durum değişimi | ease-standard | cubic-bezier(0.4,0,0.2,1) |

Hover %105, press %97,5. Düğme geri dönüşü Slint `spring(0.14)` kullanır. Fiziksel yay için referans damping oranı 0.86, stiffness 380. Mevcut lenslerin fizik parametreleri korunur. Yaylar çizim başına geçen süreyle ilerler, durunca yeni kare istemez (0 Hz). `reduce-motion` hedefe doğrudan geçer.

`Presence` koşulun dışında kalır. Görünürlük `mounted` üzerinden, giriş ve çıkış `progress` üzerinden yönetilir. `NoticePresence` son metni çıkış boyunca saklar. Kalıcı yüzeylerde içerik değişimi için `ContentTransition` kullanılır. İlk kareyi beklemek için sabit 16 ms sayaç kullanılmaz.

## Pencere ve etkileşim

- Katalogda F11 dışında pencere düğmeleri sabittir. Boş başlık alanına çift tıklama büyütür veya önceki boyuta döndürür. Taşıma 6 mantıksal piksel hareketten sonra başlar. Video yüzeyi pencere boyutunu değiştirmez.
- F11 normal pencere sırasını korur. Yalnız kullanıcının açıkça sabitlediği pencere üstte kalır. Oynatıcıda hareketsizlik denetimleri ve imleci birlikte gizler.
- Ana sayfa önerileri ekran okları veya ← / → ile değişir. Başlık görseli için önce eşleşen metaveri, ardından eklentinin şeffaf logosu kullanılır. Logosu doğrulanamayan içerik katalogda kalır. En fazla 24 aday değerlendirilir ve 8 öneri gösterilir.
- Düğmelerde kısa basma ve geri dönüş, sayfalarda solma, açılır menülerde ölçek ve opaklık geçişi kullanılır. Pencere açılış ve kapanışında video karelerini okumadan koyu bir katman geçiş yapar. Süreler `Ts` üzerinden azaltılmış hareket tercihine uyar.

## Cam katmanları

- **Shell** içinde gerçek `backdrop-blur` yalnız `Rectangle` üzerinde kullanılır. Sigma benzeri değer 10–12 px (`glass-blur` 12 px). Üst atalarda `cache-rendering-hint: true` ve `for` içindeki kartlarda blur kullanılmaz.
- **Oynatıcı** üzerinde yalnız smoothstep ile kademeli karartma (scrim) ve yarı saydam vektör cam kullanılır. libmpv child HWND görüntüsü okunmaz veya bulanıklaştırılmaz. d3d11va zero-copy ve tam ekranda DWMWA_CLOAK ile MPO bypass korunur.

Tasarım referansları [Apple DESIGN.md](https://getdesign.md/apple/design-md), Apple HIG [malzeme](https://developer.apple.com/design/human-interface-guidelines/materials), [hareket](https://developer.apple.com/design/human-interface-guidelines/motion) ve [tipografi](https://developer.apple.com/design/human-interface-guidelines/typography) kılavuzlarıdır. Ayrıca [Slint animasyonları](https://docs.slint.dev/latest/docs/slint/reference/language/animations/) ve [CS3D kaynak kaydı](../THIRD_PARTY.md) kullanılır.
