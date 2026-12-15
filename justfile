# Task runner for rust-cards-api (https://github.com/casey/just)
#
# List recipes:  just
# Recipe help:    just --list
#

set dotenv-load := true
set dotenv-path := ".env.local"

# Just uses `sh` by default, but on windows we want to use PowerShell as it is more common and easier to use.
# We will need to write custom recipes for Windows if going beyond simple passthrough commands.
set windows-shell := ["powershell.exe", "-NoLogo", "-Command"]

default:
    @just --list


# Build and run the HTTP API (release; loads config/local.toml and optional uniques-http-api/.env.local).
[group('1-run')]
api:
    cargo run -p uniques-http-api --release

# Run the demo UI dev server (Vite; proxies API calls to http://127.0.0.1:8234 by default).
[group('1-run'), unix]
demo-ui:
    cd demo-ui && npm run dev
# Run the demo UI dev server (Vite; proxies API calls to http://127.0.0.1:8234 by default).
[group('1-run'), windows]
demo-ui:
    Set-Location demo-ui; npm run dev

# Passthrough to cli-indexer (release). Example: just cli build --help
[group('1-run')]
cli *ARGS:
    cargo run -p cli-indexer --release -- {{ARGS}}

# Passthrough to cli-indexer (debug, faster iteration). Example: just cli-dev build --help
[group('1-run')]
cli-dev *ARGS:
    cargo run -p cli-indexer -- {{ARGS}}


# Fast compile check for the whole workspace.
[group('2-dev')]
check:
    cargo check --workspace

# Run clippy (linter for code quality)
[group('2-dev')]
clippy:
    cargo clippy --workspace

# Run all workspace tests.
[group('2-dev')]
test:
    cargo test --workspace

# Build release binaries for every workspace crate.
[group('2-dev')]
build:
    cargo build --release --workspace

# Quick idGd query smoke test against the merged index.
[group('3-manual-test')]
query id="24":
    cargo run -p cli-indexer --release -- query --index-dir build/full_index --set ALL_SETS --list 3 --show-effect --id-gd {{id}}

# Quick query by reference ID
[group('3-manual-test')]
get-refid id="ALT_COREKS_B_AX_04_U_10":
    cargo run -p cli-indexer --release -- query --index-dir build/full_index --set ALL_SETS --refid {{id}}

# Try pushing a collection to the API
[group('3-manual-test'), windows]
push-collection id="coll-test-1k" collection="uniques-http-api/tests/fixtures/collection/random-1000.txt":
    curl.exe -v -X POST --data-binary "@{{collection}}" http://localhost:8234/api/v2/collection/{{id}}

# Try pushing a collection to the API
[group('3-manual-test'), unix]
push-collection id="coll-test-1k" collection="uniques-http-api/tests/fixtures/collection/random-1000.txt":
    curl -v -X POST --data-binary "@{{collection}}" http://localhost:8234/api/v2/collection/{{id}}

# Build the unique index for a single set (Equinox raw JSON layout: <root_dir>/cards-unique-<set>).
[group('4-production')]
create-index set="COREKS" root_dir="../equinox-cards":
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-{{set}} --set {{set}} --out build/sets_index

# Build the unique index for a single set from a CardsData checkout (<root_dir>/data/csv/...).
[group('4-production')]
create-index-cardsdata set="COREKS" root_dir="../CardsData":
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set {{set}} --out build/sets_index

# Build and merge the unique index for all unique-bearing sets (Equinox raw JSON).
# Note: append FUGUE once unique FUGUE cards exist.
[group('4-production')]
create-index-all root_dir="../equinox-cards":
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-COREKS --set COREKS --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-CORE --set CORE --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-ALIZE --set ALIZE --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-BISE --set BISE --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-CYCLONE --set CYCLONE --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-DUSTER --set DUSTER --out build/sets_index
    cargo run -p cli-indexer --release -- build --root {{root_dir}}/cards-unique-EOLE --set EOLE --out build/sets_index
    cargo run -p cli-indexer --release -- merge --index-dir build/sets_index --sets COREKS,CORE,ALIZE,BISE,CYCLONE,DUSTER,EOLE --out build/full_index/ALL_SETS

# Build and merge the unique index for all unique-bearing sets from a CardsData checkout.
# Note: append FUGUE once unique FUGUE cards exist.
[group('4-production')]
create-index-all-cardsdata root_dir="../CardsData":
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set COREKS --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set CORE --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set ALIZE --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set BISE --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set CYCLONE --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set DUSTER --out build/sets_index
    cargo run -p cli-indexer --release -- build --source cardsdata --root {{root_dir}} --set EOLE --out build/sets_index
    cargo run -p cli-indexer --release -- merge --index-dir build/sets_index --sets COREKS,CORE,ALIZE,BISE,CYCLONE,DUSTER,EOLE --out build/full_index/ALL_SETS

# Build the combined non-unique index (+ shared families.json and artist_credits.json) from CardsData into ALL_SETS.
[group('4-production')]
build-nonunique root_dir="../CardsData" sets="CORE,COREKS,ALIZE,BISE,JUDGE,WCQ25,WCF25,WCS25,CYCLONE,DUSTER,DUSTERCB,DUSTEROP,DUSTERTOP,TCS3,MUSUBI,EOLE,EOLECB,EOLEOP,EOLETOP,FUGUE,WCS26" out="build/full_index/ALL_SETS":
    cargo run -p cli-indexer --release -- build-nonunique --root {{root_dir}} --set {{sets}} --out {{out}}

# Merge per-set indexes under build/sets_index/ into build/full_index/ALL_SETS.
[group('4-production')]
index-merge sets="COREKS,CORE,ALIZE,BISE,CYCLONE,DUSTER,EOLE":
    cargo run -p cli-indexer --release -- merge --index-dir build/sets_index --sets {{sets}} --out build/full_index/ALL_SETS

# Collapse duplicate idGd abilities on the merged full index.
[group('4-production')]
dedup-abilities index_dir="build/full_index/ALL_SETS":
    cargo run -p cli-indexer --release -- dedup-abilities --index-dir {{index_dir}}

# Compress the full index into a single .tar.zst file.
[group('4-production'), unix]
compress-index:
    tar -C build/full_index/ALL_SETS -I "zstd -19" --transform 's,^\./,,' -cvf build/full_index.tar.zst .

# Compress the full index into a single .tar.zst file (requires tar.exe and zstd in PATH).
[group('4-production'), windows]
compress-index:
    if (-not (Get-Command zstd -ErrorAction SilentlyContinue)) { throw "zstd not found in PATH" }
    tar.exe -C build/full_index/ALL_SETS -cf - . | zstd -19 -f -o build/full_index.tar.zst

# Publish merged index to GCS (requires gcloud ADC + GCS_INDEX_BUCKET in .env.local).
[group('4-production'), unix]
publish-index prefix="index":
    #!/usr/bin/env bash
    set -euo pipefail
    : "${GCS_INDEX_BUCKET:?Set GCS_INDEX_BUCKET in .env.local}"
    if [[ ! -f build/full_index.tar.zst ]]; then
      echo "build/full_index.tar.zst not found; run: just compress-index" >&2
      exit 1
    fi
    archive_object="{{prefix}}/full_index.tar.zst"
    gsutil cp build/full_index.tar.zst "gs://${GCS_INDEX_BUCKET}/${archive_object}"
    python3 - "{{prefix}}" <<'PY'
    import hashlib, json, pathlib, sys
    prefix = sys.argv[1]
    root = pathlib.Path("build/full_index/ALL_SETS")
    u = json.loads((root / "manifest.json").read_text(encoding="utf-8"))["built_at_secs"]
    nu_path = root / "nonunique" / "manifest.json"
    nu = json.loads(nu_path.read_text(encoding="utf-8"))["built_at_secs"] if nu_path.is_file() else 0
    h = hashlib.sha256()
    with open("build/full_index.tar.zst", "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    payload = {
        "version": max(u, nu),
        "archive_object": f"{prefix}/full_index.tar.zst",
        "sha256": h.hexdigest(),
    }
    pathlib.Path("build/version.json").write_text(json.dumps(payload) + "\n", encoding="utf-8")
    PY
    gsutil cp build/version.json "gs://${GCS_INDEX_BUCKET}/{{prefix}}/version.json"

# Publish merged index to GCS (requires gcloud ADC + GCS_INDEX_BUCKET in .env.local).
[group('4-production'), windows]
publish-index prefix="index":
    #!powershell.exe
    $ErrorActionPreference = "Stop"
    if (-not $env:GCS_INDEX_BUCKET) { throw "Set GCS_INDEX_BUCKET in .env.local" }
    if (-not (Test-Path build/full_index.tar.zst)) { throw "build/full_index.tar.zst not found; run: just compress-index" }
    gsutil cp build/full_index.tar.zst "gs://$($env:GCS_INDEX_BUCKET)/{{prefix}}/full_index.tar.zst"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $py = @'
    import hashlib, json, pathlib, sys
    prefix = sys.argv[1]
    root = pathlib.Path("build/full_index/ALL_SETS")
    u = json.loads((root / "manifest.json").read_text(encoding="utf-8"))["built_at_secs"]
    nu_path = root / "nonunique" / "manifest.json"
    nu = json.loads(nu_path.read_text(encoding="utf-8"))["built_at_secs"] if nu_path.is_file() else 0
    h = hashlib.sha256()
    with open("build/full_index.tar.zst", "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    payload = {
        "version": max(u, nu),
        "archive_object": f"{prefix}/full_index.tar.zst",
        "sha256": h.hexdigest(),
    }
    pathlib.Path("build/version.json").write_text(json.dumps(payload) + "\n", encoding="utf-8")
    '@
    $py | python - "{{prefix}}"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    gsutil cp build/version.json "gs://$($env:GCS_INDEX_BUCKET)/{{prefix}}/version.json"
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# Build the Cloud Run Docker image (requires deployment/production.toml; index is not embedded).
[group('4-production')]
docker:
    docker build -t uniques-http-api .

# Build and push the Cloud Run image to Artifact Registry. Example: just docker-push 0.0.8
[group('4-production'), unix]
docker-push version:
    #!/usr/bin/env bash
    set -euo pipefail
    : "${DOCKER_REGISTRY:?Set DOCKER_REGISTRY in .env.local}"
    docker build -t "${DOCKER_REGISTRY}:v{{version}}" -f Dockerfile .
    docker push "${DOCKER_REGISTRY}:v{{version}}"

# Build and push the Cloud Run image to Artifact Registry. Example: just docker-push 0.0.8
[group('4-production'), windows]
docker-push version:
    if (-not $env:DOCKER_REGISTRY) { throw "Set DOCKER_REGISTRY in .env.local" }
    docker build -t "$($env:DOCKER_REGISTRY):v{{version}}" -f Dockerfile .
    docker push "$($env:DOCKER_REGISTRY):v{{version}}"

