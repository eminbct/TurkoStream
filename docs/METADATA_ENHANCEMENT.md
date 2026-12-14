# Düşük kaliteli kapak/afiş için gelecekteki metadata iyileştirmesi (öneri, uygulanmadı)

Durum: ana sayfa kahramanı yalnızca eklentinin verdiği geniş (yatay) görseli arka plan olarak kullanır;
küçük/dikey afişler banner'a büyütülmez. Eklenti geniş görsel vermiyorsa kahraman gösterilmez.

Ücretsiz/ücretli harici metadata servisi **eklenmedi**. İleride isteğe bağlı olarak:

1. **Açık, kullanıcı onaylı sağlayıcı**: TMDB (ücretsiz anahtar, kullanıcı kendi anahtarını girer) veya
   Fanart.tv gibi. Yalnızca başlık+yıl ile arama; eşleşme güveni düşükse hiçbir şey değiştirilmez.
2. **Önbellek**: eşleşme sonucu (`provider_key + url` → `backdrop/poster url`) SQLite'ta tutulur;
   görseller mevcut güvenli disk önbelleğinden (300 MB sınırı) geçer.
3. **Gizlilik**: varsayılan kapalı; açıkken yalnızca başlık/yıl gönderilir (cihaz kimliği, izleme geçmişi yok).
4. **Kalite kuralı**: yalnızca genişlik ≥ 1280 px ve 16:9'a yakın görseller kahramana alınır;
   kalan durumlarda mevcut davranış (kahraman yok / poster kartı) korunur.
5. **Başarısızlık**: ağ hatası veya eşleşme yoksa sessizce eklentinin kendi görseline dönülür.
