# Locksmith Web (Dioxus + `unkernel` + Nix)

100% client-side PostgreSQL lock inspector running entirely in the browser with no backend server:

- **PostgreSQL 13–18 in WASM**: Boots a real Linux 7.x kernel via [`unkernel`](https://github.com/pithings/unkernel) (loaded from a pinned jsDelivr CDN URL in a Web Worker) and runs unmodified `aarch64-linux` PostgreSQL binaries fetched lazily over 9p from `cache.nixos.org`.
- **Prebuilt `initdb` snapshots**: Pre-initialized `pgdata` tarballs (`web/public/pgdata/pg{13..18}.tar.zst`, ~1.2 MB each with Zstd) are built ahead of time inside `unkernel` and fetched lazily on demand per selected version so even a first-time visit skips the ~9s `initdb` step completely.
- **Lazy 9p Nix store + Browser Cache API**: Only the store paths actually opened by PostgreSQL are downloaded and unpacked on demand, and every `.narinfo`, `.nar.*`, and `pgdata` asset is cached in the Browser Cache API.
- **Native Locksmith WASM**: Compiles `crates/locksmith` to `wasm32-unknown-unknown` and connects `tokio-postgres` directly to Postgres `127.0.0.1:5432` inside the guest over `unkernel`'s vsock TCP bridge.

## Browser requirements

Requires WebAssembly JSPI support:
- Chrome / Edge 137+
- Firefox 153+
- Safari 27+

## Local development

```sh
# 1. Pre-generate pgdata snapshots once (requires Node 24+)
npm --prefix web/scripts install
node web/scripts/generate-pgdata.mjs

# 2. Run the Dioxus dev server
rustup target add wasm32-unknown-unknown
cd web
dx serve --platform web
```

## Static deployment

Build the static bundle:

```sh
node web/scripts/generate-pgdata.mjs
cd web
dx build --platform web --release
```

The self-contained static output is emitted to `target/dx/locksmith-web/release/web/public` and deployed automatically to **GitHub Pages** via [`.github/workflows/web.yml`](../.github/workflows/web.yml) (enable Pages with Source = "GitHub Actions" in repo settings).
