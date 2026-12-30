# turkostream-sync

TurkoStream'in uçtan uça şifreli eşitleme sunucusu. Tek dosyalık bir Cloudflare Worker, her kasayı kendi SQLite Durable Object'inde tutar. Cloudflare'ın ücretsiz planı yeter, kart istemez.

## Kurulum

Uygulama varsayılan olarak `https://turkostream-sync.turkostream.workers.dev` adresini kullanır. Kendi sunucunuzu kurmak isteğe bağlıdır. Ücretsiz bir Cloudflare hesabı ve Node.js gerekir.

```sh
npx wrangler login
npx wrangler deploy
```

`deploy` çıktısındaki `https://turkostream-sync.<hesap>.workers.dev` adresini uygulamada **Ayarlar > Eşitleme > Özel Sunucu Adresi (Self-host)** alanına girin. Aynı adres bütün cihazlarda kullanılmalı, alan boşsa varsayılan sunucu kullanılır.

## Denemek

```sh
node --test            # kuralları sınar, ağ kullanmaz
node local.js 8787     # http://127.0.0.1:8787 üzerinde, bellekte çalışan sunucu
```

İkisi de `node:sqlite` kullanır, Node.js 22.13 veya yenisi gerekir.

## Sunucu ne bilir

| Bilir | Bilmez |
| --- | --- |
| Kasanın adresi (koddan türetilir, koda geri dönülemez) | Eşleştirme kodu ve şifreleme anahtarı |
| Erişim belirtecinin SHA-256 özeti | Ne izlendiği, profiller, eklentiler, anahtarlar |
| Revizyon numarası, boyut, yazma zamanı, bağlanan IP adresi | |

Worker günlük tutmaz ve `wrangler.toml` içinde Cloudflare'ın istek günlüğü kapalıdır.

## Kurallar

- `GET /v1/vault/{id}`: `Authorization: Bearer <belirteç>`. `If-None-Match` revizyonla aynıysa `304`.
- `PUT /v1/vault/{id}`: `If-Match: "<eldeki revizyon>"` zorunlu, ilk yazmada `"0"`. Başka bir cihaz araya girdiyse `409` ve güncel revizyonla `ETag`.
- İlk yazma belirtecin özetini kaydeder, sonraki her istek onunla doğrulanır.
- Bir kasa en çok 2 MiB. 512 KiB'lik satırlara bölünür, revizyonla birlikte tek işlemde yazılır.

Adresi bilen herkes yeni kasa açabilir. Bunu istemiyorsanız adresi paylaşmayın ya da Cloudflare panelinden bir hız sınırı kuralı ekleyin. `npx wrangler delete` sunucuyu bütün kasalarıyla birlikte siler.
