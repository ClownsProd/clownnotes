#!/usr/bin/env bash
# Builds the browser bundle into web/pkg. Pass --dist for the size-optimised profile.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."
profile=release
dir=release
if [[ "${1:-}" == "--dist" ]]; then profile=web-release; dir=web-release; fi
cargo build -p clown-app --lib --target wasm32-unknown-unknown --profile "$profile"
wasm-bindgen "target/wasm32-unknown-unknown/$dir/clown_app.wasm" --out-dir web/pkg --target web --no-typescript
# Icons are fetched by the browser build at runtime; serve our own copy of the
# set that ships with gpui-kit so the app never calls out to another host.
assets_manifest=$(cargo metadata --format-version 1 | python3 -c 'import json,sys; print(next(p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"]=="gpui-kit-assets"))')
mkdir -p web/assets
rm -rf web/assets/icons
cp -r "$(dirname "$assets_manifest")/assets/icons" web/assets/icons
# The server sends these to browsers that accept gzip, which cuts the download several times over.
gzip -9 -k -f web/pkg/clown_app_bg.wasm web/pkg/clown_app.js
ls -la web/pkg
