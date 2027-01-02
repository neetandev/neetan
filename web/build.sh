#!/bin/sh
# Builds the browser page into target/web/. The optional argument selects the machine features.
set -eu
cd "$(dirname "$0")/.."

target_folder="${CARGO_TARGET_DIR:-target}"
cargo build --release --target-dir "$target_folder" --target wasm32-unknown-emscripten --package web_frontend \
    --no-default-features --features "${1:-pc98}"

release="$target_folder/wasm32-unknown-emscripten/release"
output=target/web
rm -rf "$output"
mkdir -p "$output/build"
cp "$release/web_frontend.js" "$release/web_frontend.wasm" web/*.js web/style.css web/shaders/present.wgsl language/*.ini \
    "$output/build/"

# One line for each language file: its language tag and the further tags of its covers line.
(cd language && awk -F ' = ' '
    FNR == 1 { printf "%s%s", separator, substr(FILENAME, 1, length(FILENAME) - 4); separator = "\n" }
    $1 == "covers" { printf " %s", $2 }' *.ini) > "$output/build/languages.txt"

# The content of the files names their folder. A browser never mixes the cached files of two builds.
build=$(cat "$output/build/"* | cksum | cut -d ' ' -f 1)
mv "$output/build" "$output/$build"
sed "s/@BUILD@/$build/" web/index.html > "$output/index.html"
echo "$output/index.html"
