#!/bin/sh
set -e

# Download the prebuilt card index once into /app/build before starting the dev
# server when using a local index source (disk/archive). When INDEX__SOURCE is
# set to a remote source (http or object_store), uniques-http-api fetches the
# index itself and we skip the local download.
#
# Path precedence matches uniques-http-api/src/config.rs:
#   INDEX_PATH (legacy override) > INDEX__PATH > /app/build/full_index.tar.zst
# Both a prebuilt .tar.zst archive file (-f) and an unpacked index directory (-d)
# are accepted as already present.

INDEX_SOURCE="${INDEX__SOURCE:-disk}"
case "$INDEX_SOURCE" in
  [Hh][Tt][Tt][Pp]|[Oo][Bb][Jj][Ee][Cc][Tt]_[Ss][Tt][Oo][Rr][Ee])
    echo "[uniques] INDEX__SOURCE=$INDEX_SOURCE — skipping local index download."
    exec "$@"
    ;;
esac

INDEX_TARGET="${INDEX_PATH:-${INDEX__PATH:-/app/build/full_index.tar.zst}}"
INDEX_URL="https://storage.googleapis.com/taum-reunion-public/index/full_index.tar.zst"

if [ -f "$INDEX_TARGET" ] || [ -d "$INDEX_TARGET" ]; then
  echo "[uniques] index present at $INDEX_TARGET — skipping download."
else
  echo "[uniques] index not found at $INDEX_TARGET — downloading (~270 MB) from GCS..."
  mkdir -p "$(dirname "$INDEX_TARGET")"
  curl -fSL "$INDEX_URL" -o "$INDEX_TARGET.partial"
  # Guard against a 0-byte / truncated "success": don't promote (and then "skip
  # download" forever on the next start) an unusable file.
  [ -s "$INDEX_TARGET.partial" ] || { echo "[uniques] downloaded index is empty — aborting"; rm -f "$INDEX_TARGET.partial"; exit 1; }
  mv "$INDEX_TARGET.partial" "$INDEX_TARGET"
  echo "[uniques] index downloaded."
fi

exec "$@"
