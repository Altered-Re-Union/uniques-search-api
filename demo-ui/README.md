# Cards API demo UI

React + Vite demo UI for [`GET /api/v2/cards`](../docs/api-spec.md) and [`GET /api/v2/effects`](../docs/api-spec.md#get-apiv2effects-response).

Published at `https://taum.github.io/rust-cards-api/`.

## Run

**Terminal 1 — API** (from repo root):

Ensure `build/full_index.tar.zst` (or an unpacked index configured in `local.toml`) is present and `uniques-http-api/config/local.toml` exists (copied from [`uniques-http-api/config/local.toml.example`](../uniques-http-api/config/local.toml.example)):

```bash
cargo run -p uniques-http-api --release
```

Loads `uniques-http-api/config/default.toml` (`index.path = "./build/full_index.tar.zst"`) + `config/local.toml` (port **8234** by default; no `.env.local` or `INDEX_PATH` required). See the root [`README.md`](../README.md) for full setup details.

**Terminal 2 — Demo UI**:

```bash
cd demo-ui
npm install
npm run dev
```

Open the URL Vite prints (usually `http://localhost:5173`). Requests to `/api/...` are proxied to `http://127.0.0.1:8234`.

## Configuration

Copy `.env.example` to `.env` and set `VITE_API_BASE_URL` if you are not using the Vite dev proxy (e.g. production static hosting with CORS on the API).

For GitHub Pages project-site builds, also set `VITE_BASE_PATH=/rust-cards-api/` (the deploy workflow sets this automatically).

## Build

```bash
npm run build
npm run preview
```

Production-like local build (matches GitHub Pages asset paths and cross-origin API):

```bash
VITE_API_BASE_URL=https://your-api.example.com VITE_BASE_PATH=/rust-cards-api/ npm run build
npm run preview
```
