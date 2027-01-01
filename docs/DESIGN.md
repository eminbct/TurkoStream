# TurkoStream tasarım sistemi

Slint 1.19.1 ve femtovg için ortak değerler [Ts](../ui/ts.slint) içinde tanımlanır.

## 90/9/1 renk dağılımı

Nötr zemin ve içerik yaklaşık %90, metin ve kontrollerde sıcak beyaz veya grafit %9, marka vurgusu %1 yer kaplar. Nane yeşili seçimi ve başarıyı gösterir. Odak halkaları `Ts.accent` kullanır. Video üzerindeki [Theme](../ui/theme.slint) her iki temada da koyu paleti korur.

Renkler sRGB, son iki hane varsa alfa değeridir. System, Windows uygulama temasını (`system-dark`) izler. `k` açıkta 0, koyuda 1 olur.

| Ts | Dark | Light |
| --- | --- | --- |
| canvas (bg) | #0e0f11 | #f4f3f0 |
| surface | #1b1d21 | #ffffff |
| text | #f2efea | #17181b |
| text-3 | #8f8d88 | #66676a |
| glass | #14161ad1 | #fdfcfad9 |
| glass-inner-shadow | #00000040 | #00000040 |
| brand / ok | #8fdcb4 | #17694c |
| brand-soft | #8fdcb424 | #17694c1a |
| brand-deep | #0a3d2e | #dcebe3 |
| warn | #e0b062 | #875a12 |
| danger | #ef6b6b | #b83232 |
| hairline (line) | #ffffff14 | #17161417 |
| scrim | #00000080 | #00000052 |

`low-effects` camı opaklaştırır. Odak halkası klavyeyle görünür kalır. Metin kontrastı hedefi en az 4,5:1. Değişken görsel veya video üstünde `text-3` kullanmadan önce bileşik zemini denetle, gerekirse daha açık metin veya opak yüzey kullan.

## Tipografi ve ölçüler

Inter 4.1 (SIL OFL 1.1) gömülüdür. SF Pro Windows ile dağıtıma uygun değildir. Başlıkta Inter Display 24 px, gövdede Inter 14 px, ikincil metinde Inter 12 px kullanılır.

- Mantıksal 4/8 px ızgarada `space-N` değeri N × 4 px olur. Adımlar 4, 8, 12, 16, 20, 24 ve 32 px.
- Mevcut yarıçaplar korunur. `r-sm` 6, `r-card` 8, `r-md` 10, `r-lg` 14 px.
- CSS z-index yok. Poster büyürken kart araları en az 18 px, rafın üst ve alt iç boşlukları en az 12 px olmalı. femtovg mipmap üretmez. UI-1 aşamasında posterler CPU’da fiziksel piksele 1:1 çözülecek.
- Kaydırmada `content-y` ve `content-height` kullanılır. Üç HWND düzeninde pencere sürükleme `start_window_drag` ile kalır. `WindowMoveArea` kullanılmaz.

## Hareket

FAST 110 ms, BASE 180 ms (`med` takma adı), SLOW 300 ms. Basış 105 ms, hover 160 ms (kart 180 ms), seçim 220 ms, menü 210 ms, pencere 250 ms ve sayfa 280 ms. Windows’ta uygulamanın iki hareket anahtarı Slint bağlamını belirler. Sistem tercihi değiştirilmez. `reduce-motion` veya `low-effects` açıkken tüm Ts süreleri 0 ms, `glass-blur` 0 px olur.

| Amaç | Curves | Eğri |
| --- | --- | --- |
| Giriş | ease-enter | cubic-bezier(0.18,0.76,0.24,1) |
| Çıkış | ease-exit | cubic-bezier(0.32,0,0.66,1) |
| Durum değişimi | ease-standard | cubic-bezier(0.32,0,0.18,1) |

- Düğme yüzeyi imleç altındayken %102,5, basılıyken %97,5 ölçeğe gelir. İmleç ışığı 105 ms kritik yayla izler. Düğme geri dönüşünde `spring(0.14)` kullanılır.
- Birim kütlede k = 380 için doğal periyot yaklaşık 322 ms (`d-spring`). Slint’te bu değer yayın periyodudur. Yerleşme süresi hız ve hedefe bağlıdır. Etkileşimde ζ = 0,86, yatay kaydırmada ζ = 1 (`spring(0)`) kullanılır.
- `Presence` koşulun dışında kalır. `mounted` görünürlüğü, monoton `progress` en çok 160 ms süren opaklığı yönetir. Ölçek ve 8 px yükselme ayrı bir yayla yön değiştirebilir. `NoticePresence` son metni çıkış boyunca saklar. Kalıcı yüzeylerde içerik değişimi için `ContentTransition` kullanılır.
- Yatay rafta aynı yöndeki adımlar hedefe eklenir. Yön değişince başlangıç görünen konumdur. Slint 1.19.1 olayında aygıt türü yoktur. Winit tek eksende 60 mantıksal piksel katlarını satır adımı olarak iletir. Aynı değere denk gelen hassas giriş de adım sayılabilir. Diğer örnekler doğrudan uygulanır. Dikey `Flickable` kendi hareketini yönetir.
- Merceklerin mevcut yay sabitleri korunur. Aynı segment grubunda hız devredilir. Başka gruba geçiş o grubun mevcut seçiminden sıfır hızla başlar. Yaylar kareler arasında geçen süreyle ilerler ve durunca yeni kare istemez. Hareket veya efekt azaltılınca doğrudan hedefe gidilir.

## Pencere ve etkileşim

- Katalogda F11 dışında pencere düğmeleri sabittir. Boş başlık alanına çift tıklama büyütür veya önceki boyuta döndürür. Taşıma 6 mantıksal piksel hareketten sonra başlar. Video yüzeyi pencere boyutunu değiştirmez.
- F11 normal pencere sırasını korur. Yalnız kullanıcının açıkça sabitlediği pencere üstte kalır. Oynatıcıda hareketsizlik denetimleri ve imleci birlikte gizler.
- Ana sayfa önerileri ekran okları veya ← / → ile değişir. Başlık görseli için önce eşleşen metaveri, ardından eklentinin şeffaf logosu kullanılır. Logosu doğrulanamayan içerik katalogda kalır. En fazla 24 aday değerlendirilir ve 8 öneri gösterilir.
- Düğmelerde kısa basma ve geri dönüş, sayfalarda solma, açılır menülerde ölçek ve opaklık geçişi kullanılır. Pencere açılış ve kapanışında video karelerini okumadan koyu bir katman geçiş yapar. Süreler `Ts` üzerinden azaltılmış hareket tercihine uyar.

## Cam katmanları

- 1 px speküler kenar için `glass-rim-145` kullanılır. Koyu temada 145° boyunca beyazın alfa değerleri %0, %35, %70 ve %100 konumlarında sırasıyla 52, 1f, 0d ve 2e (onaltılık) olur. Açık temada beyaz kenarın ortasında ince grafit gölge vardır. Mercekte aynı yönde Fresnel yansıması, sıcak beyaz ve düşük yoğunlukta nane tonu kullanılır. RGB ayrışması kanal başına en çok 0,4 fiziksel pikseldir.
- [Liquid Glass](../src/liquid_glass/gl.rs) sekme ve anahtar için ayrı arka plan dokuları tutar. İlk yükleme ve boyut değişimi depolama ayırır. Aynı boyutta renk veya geometri değişince `glTexSubImage2D` ile veri güncellenir. CPU çizimi ve mipmap üretimi yalnız bu durumlarda çalışır. Konum ve basış önbellek anahtarına girmez.
- [Shader](../src/liquid_glass/shaders.rs) kaydırıcı kanalını ve dolgusunu doğrudan hesaplar. `u_fill`, `u_fill_color` ve `u_track_color` hareket sırasında doku yüklemesi gerektirmez. Anahtarın dolgu oranı da GPU’da uygulanır. Çıkış için çift tampon ve gecikmeli silme korunur. 240 Hz hedefi için gerçek donanımda kare süresi ayrıca ölçülür.

- **Shell** içinde gerçek `backdrop-blur` yalnız `Rectangle` üzerinde kullanılır. Sigma benzeri değer 10–12 px (`glass-blur` 12 px). Üst atalarda `cache-rendering-hint: true` ve `for` içindeki kartlarda blur kullanılmaz.
- **Oynatıcı** üzerinde yalnız smoothstep ile kademeli karartma (scrim) ve yarı saydam vektör cam kullanılır. libmpv child HWND görüntüsü okunmaz veya bulanıklaştırılmaz. d3d11va zero-copy ve tam ekranda DWMWA_CLOAK ile MPO bypass korunur.

Tasarım referansları [Apple DESIGN.md](https://getdesign.md/apple/design-md), Apple HIG [malzeme](https://developer.apple.com/design/human-interface-guidelines/materials), [hareket](https://developer.apple.com/design/human-interface-guidelines/motion) ve [tipografi](https://developer.apple.com/design/human-interface-guidelines/typography) kılavuzlarıdır. Ayrıca [Slint animasyonları](https://docs.slint.dev/latest/docs/slint/reference/language/animations/) ve [CS3D kaynak kaydı](../THIRD_PARTY.md) kullanılır.
