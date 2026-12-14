#!/bin/sh
# Builds a static x86_64 Linux release archive in dist/.
# Needs docker; the build runs in the rust:alpine image so the binary links
# against musl statically and runs regardless of the host glibc version.
set -eu

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
target=x86_64-unknown-linux-musl
name="synergy-middle-v$version-x86_64-linux"

docker run --rm \
    -u "$(id -u):$(id -g)" \
    -v "$PWD":/src -w /src \
    -e CARGO_HOME=/src/target/cargo-home \
    rust:alpine \
    cargo build --release --locked --target "$target"

bin="target/$target/release/synergy-middle"
if ! file "$bin" | grep -qE "statically linked|static-pie linked"; then
    echo "$bin is not statically linked" >&2
    exit 1
fi

mkdir -p "dist/$name"
cp "$bin" "dist/$name/"
cp contrib/config.example.yaml contrib/synergy-middle.service install.sh \
    README.md README.ko.md LICENSE "dist/$name/"
tar -C dist -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" > SHA256SUMS)
echo "dist/$name.tar.gz"
cat dist/SHA256SUMS
