# Altyazı çevirisi: kalite incelemesi (Aşama 6)

Kapsam: neden Türkçe çıktının doğal olmadığı, veri kaybı var mı, hangi çözüm önerilir.
Büyük model indirilmedi, ücretli API çağrılmadı, kullanıcı altyazısı üçüncü tarafa gönderilmedi.
Canlı denemede yalnızca uydurma 8 örnek cümle kullanıldı.

## Bulgular

| # | Bulgu | Kanıt | Durum |
|---|-------|-------|-------|
| 1 | Küfür/sansür filtresi yok; "hell", "shit", "son of a bitch" yumuşatılmıyor | Örnek çağrı: "Defol buradan!", "Seni orospu çocuğu." | Sorun değil |
| 2 | Satır ayracı `\n\n` iki uç noktada da korunuyor (8/8) | Aynı çağrı | Sorun değil |
| 3 | **Bağlamsız, satır-bazlı çeviri**: alaycılık ve deyimler sözlük anlamıyla çıkıyor | "Yeah, right. Like that's gonna work." → "Evet, doğru. Bu işe yarayacak gibi." (alay kaybolur); "Break a leg" → "Bacağını kır" | **Asıl neden** |
| 4 | Cinsiyet/hitap/tekil-çoğul bilgisi yok (konuşan, muhatap bilinmiyor) | Mimari: her satır bağımsız, sadece bitişik satırlarla aynı istekte | Asıl neden (2) |
| 5 | `sl=auto` dil tespiti kısa satırlarda yanılabilir | Kod: `translate.rs` | Küçük risk |
| 6 | `strip_tags` `{…}`/`<…>` içeriğini siler (ASS çizimleri, italik vb.) | `subtitle_extract.rs` | Biçim kaybı, metin kaybı değil |
| 7 | **Satır sayısı uyuşmazlığı sessizce kayıyordu**: yanıt bölünce/birleşince sonraki satırlar zaman damgasına göre kayıyor ve tamamlanmış gibi kaydediliyordu | `apply_chunk` sayım yapmıyordu | **Düzeltildi** |
| 8 | **Önbellek çakışması**: dosya yalnızca `dosya_adı.sid.dil` ile adlanıyordu; farklı klasörlerde aynı adlı bölümler (veya URL akışlarında "master") birbirinin çevirisini alıyordu | `build_sub_path` | **Düzeltildi** |

## Yapılan düzeltmeler (`src/translate_job.rs`)

- `apply_chunk` artık parça sayısını doğruluyor; uyuşmazsa hiçbir şey yazmaz → parça ikinci tura düşer, orada da uyuşmazsa satır satır çevrilir. Ana sorunun (kayma) yan etkisi olarak zaman/biçim alanlarına dokunulmaz.
- Önbellek dosya adına tam yolun FNV-1a özeti eklendi (kararlı, bağımlılık yok).
- Birim testleri: `apply_chunk_rejects_a_changed_line_count`, `same_stem_in_different_folders_gets_different_cache_files` (7/7 geçti).
- Biçim/zamanlama: SRT/ASS/VTT zaman damgası ve konuşmacı/stil alanları çeviri sırasında hiç gönderilmiyor, yalnızca metin gidiyor — korunuyor.

## Seçenekler

| Seçenek | Kalite | Maliyet | RAM / VRAM | Gizlilik | Not |
|---------|--------|---------|-----------|----------|-----|
| A. Mevcut: resmi olmayan Google uç noktaları (hızlı MT) | Orta; deyim/alay zayıf | Ücretsiz | ~0 | Altyazı Google'a gider (rıza kapısı var) | Resmi olmayan uç, kararlılığı garanti değil |
| B. İsteğe bağlı bulut LLM (kullanıcının kendi API anahtarı) | Yüksek; bağlam, hitap, deyim | Kullanıcıya ait, ~bölüm başına birkaç yüz bin token mertebesi (ölçülmedi) | ~0 | Altyazı üçüncü tarafa gider → ayrı, açık rıza şart | Anahtar yerel saklanır, varsayılan kapalı |
| C. Yerel llama.cpp (Vulkan) | Orta–yüksek (modele bağlı) | Ücretsiz, ilk indirme çok GB | 7B Q4 ≈ 5 GB VRAM/RAM (tahmin, ölçülmedi); RX 7800 XT'de sığar | Veri cihazda kalır | Ek bağımlılık ve model yönetimi; her cihaza uygun değil |

Not: B ve C için kalite/maliyet/bellek rakamları yayınlanmış tipik değerlere dayanan tahmindir; bu depoda ölçülmedi. `geledek` ve `local-llm-subtrans` mantık referansı olarak kullanılacaksa (GPL notu `THIRD_PARTY.md`'ye işlenerek) bu aşamada koda alınmadı.

## Öneri

1. Varsayılan A kalsın (hızlı, ücretsiz, rıza kapılı); bu aşamadaki düzeltmeler en kötü hatayı (kayma, yanlış önbellek) giderdi.
2. Kaliteyi asıl yükseltecek adım: **bağlamlı gruplama** — çeviri isteğine komşu satırlar (±3) bağlam olarak eklenip yalnızca hedef satırlar alınır; hitap/cinsiyet ipucu için konuşmacı alanı (ASS `Name`) bağlama yazılır. Bu A ve B için aynıdır.
3. Sonra B'yi **isteğe bağlı**, varsayılan kapalı, açık rıza ve kullanıcının kendi anahtarıyla ekle (gerekirse C aynı arayüzün ikinci arka ucu olur). Zorunlu AI servisi yok.

## Doğrulanmadı

- Gerçek bir film/dizi altyazısında A'nın doğal olma düzeyi ölçülmedi (kullanıcı verisi gönderilmedi).
- Satır-satır yedek yolu ve uyuşmazlık tekrarı yalnızca birim düzeyinde (`apply_chunk`) test edildi; ağ gerektiren tam akış denenmedi.
