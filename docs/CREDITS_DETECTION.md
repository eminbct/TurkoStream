# SmartSkip — intro / özet / jenerik tespiti

Kod: `src/services/smartskip/` (model, çevrim içi, parmak izi, depo), `src/bridge/smartskip.rs` (oturum, panel), `src/bridge/credits.rs` (bölüm başlığı eşleme, SmartSkip kapalıyken eski kart).

## Kaynaklar (öncelik sırası)
1. **Kullanıcı / öğrenilen** — yerel analizin bulduğu segmentler (`learned-v1.json`, içerik + sürüm ile). Geri alınan otomatik atlama "yanlış" olarak kaydedilir; o segment bir daha otomatik atlanmaz (en fazla Orta güven, yalnızca düğme).
2. **Bölüm (chapter) başlıkları** — Intro/Opening/OP/Açılış, Recap/Önceki bölüm; jenerik `credits::from_chapters`. Yalnızca başlık; konumdan çıkarım yok. Jenerikten sonra bölüm varsa `PostCredits` olarak korunur.
3. **Çevrim içi** (yalnızca katalog bölümleri, eklentinin `syncIds` kimlikleriyle; ayar ile kapatılabilir):
   - SkipDB (`imdb_id`, sezon, bölüm, süre): `exact` + güven ≥0,7 → Yüksek; `exact/shifted` → Orta; `agnostic/out-of-range` → Düşük.
   - IntroDB (`imdb_id`), TheIntroDB (`tmdb` > `tvdb` > `imdb`): en fazla Orta.
   - AniSkip: yalnızca anime + MAL kimliği; bölüm uzunluk farkı ≤2 sn Yüksek, ≤15 sn Orta, fazlası atılır. Anime modunda diğerleri en fazla Düşük.
   - Eklenti kimlik vermezse (ör. RecTV `syncIds` boş) IMDb kimliği başlıktan bulunur (`online::resolve_title`), sıra: disk önbelleği (`ids-v1.json`; bulundu 30 gün, yok 1 gün; ağ hatası kaydedilmez) → SkipDB `api/titles/search` → TVmaze `search/shows` (yalnızca dizi) → IMDb öneri. Yalnızca başlık gider, anahtar/üyelik yok. Katı eşleme: katlanmış başlık birebir + tür + yıl ±1; aynı adlı birden çok başlıkta yalnızca tek tam yıl, yoksa kimlik yok ("N aynı adlı başlık" tanıda görünür). Anime için yapılmaz (AniSkip yalnızca doğrulanmış MAL kimliğiyle). Çözüm oynatmayı geciktirmez: video başlar, sorgu arka planda (GoT: önbellekten 0 ms, ilk sorguda 432 ms).
   - TMDB anahtarı ve elle doğrulama ekranı yok (anahtar zorunlu olmasın kuralı); kimlik bulunamazsa yalnızca yerel analiz çalışır ve tanıda "kimlik yok" yazar.
   - Gönderilen yalnızca kimlik, sezon, bölüm, süre. Medya URL'si, token, çerez, ses/görüntü gönderilmez; katkı yüklenmez. HTTPS zorunlu, TLS doğrulaması açık, 4/6 sn zaman aşımı, 500 ms aralıklı sıra, hata sonrası 5 dk / 429 sonrası 10 dk soğuma, 6 sa olumlu+olumsuz önbellek, yanıt ≤256 KB.
4. **Yerel ses parmak izi** — yalnızca bilgisayardaki dosyalar (`SxxEyy` adlı, aynı klasör/dizi/sezon). Ayrıntı aşağıda.

Çakışan veri körü körüne birleştirilmez (`segment::merge`): aynı türde uyumlu (başlangıç/bitiş ±3 sn) adaylar desteklenir; seçim sırası kullanıcı > güven > **bağımsız kaynak desteği** > kaynak önceliği. Yani aynı güvende, birbirine uyan iki kaynak tek başına kalan daha öncelikli kaynağı yener (GoT S1E1: SkipDB jenerik 3624 vs IntroDB 3631,5 + TheIntroDB 3630,3 → 3631,5; gerçek jenerik ~3630, 3624 son sahnenin ortası). Süreyi bilmeyen kaynağın kesimi bölüm sonunu ≤15 sn aşabilir (kırpılır); daha fazlası başka sürüm sayılıp atılır. Seçilen aralığın güveni, onu **tehdit eden** en az Orta güvenli aday varsa Orta'ya iner (yönlü kural): intro/özet için diğer aday >3 sn sonra başlıyor ya da >3 sn önce bitiyorsa; jenerik için yalnızca >3 sn sonra başlıyorsa (daha erken başlayan jenerik adayı, ardından gelen içeriği tehdit etmez). Başlangıç ve bitiş ayrı değerlendirilir; güvenilmeyen sınır kesin gösterilmez, çoğunluk oyu yoktur. Yalnızca süre eşleşmesi otomatik atlama için yeterli sayılmaz (`duration_checked`). Sürüm = bölüm süresi (mpv `duration`); öğrenilen veri ±1,5 sn dışındaki kesimlerde kullanılmaz, SkipDB eşleşmesi kendi `match` alanıyla (exact ≤2 sn, shifted ≤15 sn) denetlenir.

## Yerel analiz
- ffmpeg alt süreci (düşük öncelik, pencere yok) seçili ses izini 11025 Hz mono PCM olarak boruya verir; `rusty-chromaprint` (saf Rust) parmak izini çıkarır. Diske WAV yazılmaz, fpcalc yok.
- Baş penceresi `min(600 sn, %40)`, kuyruk `clamp(%25, 120–420 sn)` (≤%50).
- Eşleştirici Streamee `intro_skipper.rs` mantığından uyarlandı (GPL-3.0). Ek korumalar: sessizlik/logo gibi düşük çeşitlilikli aralıklar reddedilir; intro 15–120 sn, jenerik 10–420 sn.
- Uzlaşı: ≥2 kardeş bölüm aynı aralıkta (başlangıç ±5 sn, uzunluk ±10 sn) → Yüksek; 1 → Orta. Bildirilen aralık uyuşanların kesişimidir. Kanıtsız zaman üretilmez.
- Ses dili/izi kimliği (`lang=xx` ya da etiketsiz konum) karışmaz; dosya anahtarı yol+boyut+mtime.
- Tek işçi (küresel kilit), oynatmanın 10. saniyesinden sonra, oturum değişince iptal; çalışma başına en fazla 2 yeni kardeş dosya.
- Önbellek: `%LOCALAPPDATA%\KasmayanStream\smartskip\fp-v1` (sezon başına ≤24 dosya, toplam ≤4 MB, eskisi önce silinir), `learned-v1.json` (≤2000 kayıt). Ayarlar → SmartSkip → "Öğrenilen verileri temizle".

### Akış (katalog) bölümleri — `stream.rs`
Yalnızca oynatıcının zaten indirdiği veri kullanılır: ikinci indirme, ikinci oynatıcı, HTTP vekili yok. TLS, başlıklar, HLS, seek ve AppContainer oynatma yolunda hiçbir şey değişmez.
- mpv `demuxer-cache-state` 2 sn'de bir okunur (yalnızca dizi bölümü, yerel analiz açık, işçi boşta, önbellek beklemesi yokken). **Aşamalı baş**: baş penceresi 120 sn'lik parçalarla (`plan_head_piece`) önbelleğe geldikçe dinlenir; önbellek büyümeyi bırakırsa en az 30 sn'lik parça alınır. Parçalar orijinal PTS'leriyle baş vektörüne yerleştirilir (`EpisodeFp::splice_head`); dinlenmemiş yuvalar dosyaya özgü rastgele dolguyla doldurulur (eşleşmez). Kapsam (`head_cov`) diske yazılır: aynı aralık bir daha işlenmez, kaldığın yerden devamda yalnızca eksik boşluklar dinlenir. Geç başlayan intro (GoT 7:24) artık bulunabilir.
- Kanıtsız sınır yok: sınırı bir kapsam kenarına değen intro reddedilir (ör. 20,06'dan devam edilen bölümde intro başlangıcı kanıtlanamaz). Sezonun ilk kaydında tahmin yapılmaz.
- Kuyruk, akış sonu önbelleğe girince planlanır.
- mpv `dump-cache` pencereyi ~8 MiB parçalarla (2–30 sn) geçici Matroska dosyalarına yazar (`tmp/smartskip-*`, iş bitince silinir); parça arası 60 ms. Parça başına çekirdek kilidi ölçümü: 11 Mbps 1080p60 akışta ≤12 ms (fast, prototip).
- `dump-cache` videoyu bir sonraki ana kareye kadar sürdürür, sesi istenen sonda keser; zaman 0'a kaydırılır. Hizalama Matroska süresinden değil, ses bloklarından bulunan ses sonundan yapılır (`mkv_audio_end`): `inpoint = ses_sonu − (b − a)`. Parçalar ffmpeg concat + `aresample=async=1000` ile tek zaman çizgisi olarak Chromaprint'e verilir.
- Parmak izi `stream|<içerik>` anahtarıyla aynı sezon deposuna yazılır; eşleştirici, uzlaşı ve öğrenme yerel dosyalarla aynıdır.
- Sınırlar: oynatma başın ötesinden başlarsa baş önbellekte olmaz, o kısım analiz edilmez (analiz için seek yapılmaz). Sezonun ilk izlenen bölümü için kardeş yoktur (refs 0); tespit ikinci bölümden itibaren olur.

### Sınır kanıtı — `refine.rs`
intro-skipper'dan (GPL-3.0): her intro/özet aday bitişi için `[bitiş −5, bitiş +2]` penceresi; ffmpeg `silencedetect=noise=-50dB:d=0.33` ve (144p'de) `blackdetect=d=0.1:pix_th=0.10`. Akışta yalnızca mpv önbelleğinin zaten kapsadığı pencereler, yerelde dosyanın kendisi okunur; her pencere bir kez.
- Tek bitiş grubu + kanıt → bitiş penceredeki ilk sessizliğe (yoksa ilk siyah kareye) oturtulur; güven değişmez.
- Çelişen bitişler, hepsi analiz edilmiş ve yalnızca biri kanıtlı → o grup kalır, diğerleri Düşük; başlangıcı bağımsız bir kaynak doğruluyorsa Yüksek.
- Kanıt yoksa ya da birden çok bitişte varsa: "ayırt etmedi, elle düğme". Siyah kare tek başına jenerik kanıtı değildir; yalnızca var olan adaylar arasında seçim yapar. Parmak izi tek başına intro kanıtı değildir (≥2 kardeş gerekir).

## Oynatıcı davranışı
- İntro/özet: sağ altta cam panel "İntroyu Atla". Yüksek güven + otomatik atlama açık → 3/5/10 sn geri sayım (medya zamanıyla; duraklatma/yükleme durdurur), sonra atlar; "İntroyu İzle" iptal eder. Geri sayım segment bitişini aşmaz. Atladıktan sonra 8 sn "Geri al". İptal edilen/geri alınan segment o oturumda yeniden geri saymaz. Seek, bölüm/kaynak değişimi ve kapanış çalışan işleri iptal eder. Sezon başında izle seçeneği ilk bölümde otomatik atlamayı kapatır.
- Jenerik: "Sonraki Bölüm" kartı (katalogda sonraki bölüm görseli, ad, S/B); sonraki bölüm yoksa kart da yok. Otomatik geçiş (ayar: "Otomatik sonraki bölüm", varsayılan açık; geri sayım ayrı ayar `outro_countdown_secs`, varsayılan **4 sn**; intro 5 sn kalır) yalnızca jenerik güvenilir (Yüksek, tehditsiz) **ve** ardında içerik yoksa; aksi halde yalnızca kart ve nedeni (`manual_reason`, tanıda görünür). Geri sayım medya zamanıyla: duraklatma/yükleme bekletir; seek, kaynak/bölüm değişimi ve kapanış iptal eder; "Jeneriği izle" iptal eder ve o segment bir daha geri saymaz. "Sonraki Bölüm" anında geçer. Geçiş EOF beklemez ve tam bir kez olur. Siyah kare/metin/sessizlik tek başına geçiş tetiklemez. Jenerik bilinmiyorsa son `min(60 sn, %15)` içinde yalnızca öneri kartı. Sezon sonunda listedeki sonraki sezonun ilk bölümüne geçilir; son bölümden sonra bölüm uydurulmaz. SmartSkip geçtiyse EOF ikinci kez geçmez.
- Klavye: Enter paneldeki birincil eylem (atla / geri al / sonraki bölüm). Panel denetimler gizlenince de görünür kalır.
- SmartSkip kapalıyken hiçbir işçi ve çevrim içi sorgu çalışmaz; eski bölüm başlığı tabanlı kart davranışı geçerli olur.

## Tanı (Ayarlar → SmartSkip)
Son oynatılan bölüm için: kimlikler ve kaynağı, her API'nin durumu (bulundu N / boş / hata / soğuma / sorgulanmadı), adaylar (kaynak, aralık, güven), seçilen sınırlar ve çelişkiler, sınır kanıtı notları, yerel kapsam ("baş X/Y sn dinlendi · son … · sezonda N kayıt"), parmak izi sayısı ve otomatik eylemin neden yapılmadığı. URL, çerez, başlık, token ve medya içeriği loglanmaz/gösterilmez.

## Doğrulama (Operasyon 02)
- Birim testleri: segment modeli/akış (geri sayım, duraklatma, seek, geri alma, EOF), sağlayıcı ayrıştırıcıları, eşleştirici (ortak tema, yeniden kodlama toleransı, logo/sessizlik/yabancı ses reddi, özet/tema ayrımı), bölüm adı ayrıştırma, pencereler.
- Gerçek ses (ffmpeg + Chromaprint, `#[ignore]` test, `KASMAYANSTREAM_SS_MEDIA`): 3 bölümlük sentetik sezonda intro/jenerik ±1,5 sn, post-credits sahnesi korunuyor, farklı dil izi reddediliyor.
- Canlı çevrim içi (`#[ignore]` test): Breaking Bad S1E2 için SkipDB/IntroDB/TheIntroDB yanıtları; bilinmeyen kimlik boş; ikinci sorgu önbellekten.

## Doğrulama (Operasyon 02b — gerçek kullanım düzeltmeleri)
- Bildirilen belirtilerin nedenleri: (1) çalıştırılan `target/release` exe SmartSkip'ten önceki derlemeydi (ayar sekmesi ve panel yoktu); (2) RecTV `syncIds` vermiyor → çevrim içi sorgu hiç yapılmıyordu; (3) jenerik kartı eski süre tabanlı yedekten geliyordu.
- Ayarlar: `auto_next` ayrı alan (varsayılan açık); eski config'lerde kullanıcının diğer değerleri korunur (test). Varsayılanlar: otomatik intro açık, geri sayım 5 sn.
- Birim: 152 test (148 + başlıktan IMDb, eski ayar, akış planı/MKV ses sonu, birleştirme desteği).
- `dump-cache` prototipi (`#[ignore]`, fast): 120 KB/s HLS — baş 0–144 sn, intro 34,06–79,51 (dosyadan 34,06–78,39), jenerik 296,30–337,42 (dosya 296,18–337,29). 11 Mbps 1080p60 HLS — baş 4,1 sn'de hazır, 1,59 sn döküm, çekirdek ≤11,8 ms; intro 34,55–78,39, jenerik 295,98–337,46.
- Uçtan uca katalog (yerel HLS + test eklentisi, yalıtılmış veri, fast exe): B1 kimliksiz → başlık sorgusu boş, baş/kuyruk analizi 4,6/2,4 sn; B2 intro 34–78 + jenerik 296–337 Orta (1 kardeş), post-credits 337–360 korunuyor; B3 2 kardeş → Yüksek: 5 sn geri sayım ve otomatik atlama, denetimler gizliyken panel ve "Geri al" görünür, jenerik kartı 299 sn'de gecikmesiz, ardında içerik yok → 5 sn sonra B4'e geçiş. Vision (FSRCNNX+CAS) + Smart Audio (dialoguenhance) açıkken aynı sonuç, 0 kare düşmesi.
- Gerçek RecTV GoT S1E1 (veri kopyasıyla): başlıktan tt0944947, çevrim içi 0,5–0,9 sn; "İntroyu Atla" denetimler gizliyken görünür; jenerik kartı düzeltmeden sonra son sahneden sonra (~3631 sn) çıkıyor.
- Açık kalan: GoT intro'su için SkipDB 443,6–457,2 ile TheIntroDB 446,2–545,2 başlangıçta uyuşup bitişte çelişiyor; destek eşit olduğu için öncelikli SkipDB'nin kısa aralığı kullanılıyor (düğme 457'de kayboluyor, jenerik ~545'e kadar sürüyor). Genel ve güvenli bir karar kuralı bulunmadı; üçüncü kaynak ya da akıştan parmak izi (intro baş penceresinin dışında) olmadan çözülmüyor. Ayarlar sekmesi koyu/açık temada ve kaydırmada elle doğrulandı; kalıcılık ve "Öğrenilen verileri temizle" (35 KB → 0) doğrulandı.

## Doğrulama (Operasyon 02c — son zekâ ve kararlılık)
- Kök nedenler: (1) jenerik otomatik geçişi, jenerikten *önce* başlayan bir Orta aday güveni düşürdüğü için hiç çalışmıyordu (yön gözetmeyen çelişki kuralı) → yönlü `threatens`; (2) jenerik geri sayımı intro ile ortaktı → ayrı 4 sn ayarı; (3) baş penceresi tampon sınırında bitiyordu → aşamalı parçalar + kalıcı kapsam; (4) intro bitiş çelişkisi kanıtsız seçiliyordu → sınır kanıtı ya da elle düğme.
- HLS fixture (fast exe, yalıtılmış veri): B3 intro geri sayımı t 19,59→24,59, duvar saati 5,004 sn; jenerik t 299,34→303,34, 4,004 sn, EOF'tan 37 sn önce, tek geçiş; B4 0,62 sn sonra yüklendi. Geri sayımda seek → "kullanıcı iptal etti", yeniden başlamıyor; duraklatmada sayaç 6 sn sabit; "Jeneriği izle" sonrası EOF'a kadar geçiş yok; B4 20,06'dan devam → intro başlangıcı kanıtsız, reddedildi.
- Gerçek GoT S1E1 (RecTV veri kopyası): kimlik SkipDB'den (önbellek 0 ms), çevrim içi 0,4–1,0 sn; jenerik 3632–3695 IntroDB Yüksek → geri sayım t 3631,57→3635,57, duvar saati 4,004 sn (EOF'tan ~60 sn önce), S1B2 yüklendi (loadLinks 720 ms, ilk kare 1,2 sn); B2 intro 6–105 Yüksek → 5,005 sn geri sayım ve atlama.
- GoT S1E1 intro: SkipDB 443,6–457,2 / TheIntroDB 446,2–545,2. Her iki bitiş penceresinde −50 dB sessizlik ve siyah kare yok (452,2–459,2: 0/0; 540,2–547,2: 0/0) → karar verilmedi, yalnızca düğme (Orta). Bu dürüst sonuçtur; kural GoT'a özel değildir.
