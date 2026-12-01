# rust9router

Fondasi gateway AI berbasis Rust yang terinspirasi oleh [9Router](https://github.com/decolua/9router). Proyek ini **belum merupakan port 9Router yang setara**: OAuth, konversi format Claude/Gemini, token saver, pelacakan kuota, manajemen provider melalui dashboard, dan integrasi khusus provider belum tersedia.

## Fitur

- API OpenAI-compatible: `GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/completions`, dan `POST /v1/embeddings`.
- Meneruskan respons dan streaming SSE dari provider OpenAI-compatible tanpa mengubah formatnya.
- Alias model dan fallback berurutan saat koneksi gagal, respons 429/5xx, atau kunci provider tidak tersedia. Fallback hanya sebelum respons diteruskan; streaming yang terputus tidak diulang.
- Dashboard read-only di `/dashboard` dan health check di `/health`.
- Kunci API gateway opsional; kredensial provider dibaca dari environment dan tidak ditampilkan di dashboard.

## Menjalankan

Persyaratan: Rust stable (1.74 atau lebih baru) dan `curl` di PATH dengan dukungan HTTPS. Tidak ada dependensi crate eksternal.

```sh
cp routes.example.conf routes.conf
export OPENAI_API_KEY='kunci-provider-anda'
# Opsional tetapi disarankan, terutama jika server dapat diakses pihak lain:
export ROUTER_API_KEY='kunci-untuk-klien'
cargo run --release
```

Buka `http://127.0.0.1:20128/dashboard`. Server hanya mendengarkan localhost secara default. `HOST`, `PORT`, dan `ROUTER_CONFIG` dapat digunakan untuk mengganti alamat, port, dan file konfigurasi. Jika mengikat ke jaringan publik, selalu atur `ROUTER_API_KEY` dan gunakan reverse proxy dengan TLS; dashboard sendiri hanya menerima kunci melalui input dan tidak menyimpannya di browser. Endpoint `/health` dan halaman dashboard tidak memerlukan autentikasi, tetapi data dashboard dan API memerlukannya saat kunci disetel. Ini bukan sistem multi-user atau proteksi terhadap brute force.

`routes.conf` menggunakan satu entri per baris:

```text
model-publik | URL-provider-termasuk-v1 | model-provider | NAMA_ENV_KUNCI
```

Gunakan `-` untuk provider tanpa kunci. Entri dengan model publik yang sama dicoba sesuai urutan. Perubahan file dan environment memerlukan restart. Contoh ada di `routes.example.conf`. URL harus dikendalikan administrator; jangan izinkan pengguna tak tepercaya mengubah konfigurasi.

```sh
curl http://127.0.0.1:20128/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -H 'Authorization: Bearer kunci-untuk-klien' \
  -d '{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"Halo!"}]}'
```

Jika `ROUTER_API_KEY` tidak disetel, header Authorization tidak diperlukan. Gunakan `"stream": true` untuk streaming jika didukung provider. Router hanya meneruskan JSON ke provider OpenAI-compatible; tidak semua provider mendukung semua endpoint atau parameter. URL provider, model, dan kunci harus valid. `curl` harus dapat menjangkau provider; kuota dan biaya mengikuti kebijakan provider.

## Pengujian

```sh
cargo test
python3 tests/integration.py
```

Tes integrasi menjalankan mock provider lokal, sehingga tidak memerlukan kredensial atau akses internet. Statistik disimpan di memori dan direset saat restart. Server ditujukan untuk penggunaan lokal / tepercaya, bukan pengganti gateway production yang diperkeras atau kompatibilitas penuh dengan 9Router.
