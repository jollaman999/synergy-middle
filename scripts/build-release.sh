#!/bin/sh
# Builds the x86_64 release archives in dist/. Needs docker.
#   linux:   built in an old Debian image (glibc 2.31) so the binary also runs
#            on older distributions; fails if it needs a newer glibc.
#   windows: cross-built with mingw-w64 in the image from scripts/Dockerfile.windows.
# A failed Windows build is reported and the Linux archive is still written.
set -eu

usage() {
    echo "usage: $0 [linux] [windows]    (default: both)"
}

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
linux_image=rust:1.97.1-bullseye
max_glibc=2.31
win_image=synergy-middle-build-win:local
win_target=x86_64-pc-windows-gnu
stage=target/release-stage

build_linux=0
build_windows=0
[ $# -gt 0 ] || set -- linux windows
for arg in "$@"; do
    case $arg in
    linux) build_linux=1 ;;
    windows) build_windows=1 ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        usage >&2
        exit 2
        ;;
    esac
done

in_docker() {
    image=$1
    shift
    docker run --rm \
        -u "$(id -u):$(id -g)" \
        -v "$PWD":/src -w /src \
        -e CARGO_HOME=/src/target/cargo-home \
        "$image" "$@"
}

rm -rf "$stage"
mkdir -p dist "$stage"
archives=""
failed=""

if [ "$build_linux" = 1 ]; then
    name="synergy-middle-v$version-x86_64-linux"
    target_dir=target/docker-linux
    echo "== building $name in $linux_image"
    in_docker "$linux_image" env CARGO_TARGET_DIR="/src/$target_dir" \
        cargo build --release --locked
    bin="$target_dir/release/synergy-middle"

    echo "== ldd $bin (glibc $max_glibc)"
    deps=$(in_docker "$linux_image" ldd "$bin")
    echo "$deps"
    if echo "$deps" | grep -q "not found"; then
        echo "$bin does not load on glibc $max_glibc" >&2
        exit 1
    fi
    # shellcheck disable=SC2016
    need=$(in_docker "$linux_image" sh -c \
        'objdump -T "$1" | grep -o "GLIBC_[0-9][0-9.]*" | sed "s/^GLIBC_//" | sort -uV | tail -n 1' \
        sh "$bin")
    echo "== needs GLIBC_$need (limit GLIBC_$max_glibc)"
    top=$(printf '%s\n%s\n' "$need" "$max_glibc" | sort -V | tail -n 1)
    if [ -z "$need" ] || [ "$top" != "$max_glibc" ]; then
        echo "$bin needs glibc $need, newer than $max_glibc" >&2
        exit 1
    fi

    mkdir -p "$stage/$name"
    cp "$bin" install.sh contrib/config.example.yaml contrib/synergy-middle.service \
        contrib/synergy-middle.desktop contrib/synergy-middle-settings.desktop \
        contrib/synergy-middle.svg scripts/trace-summary.py README.md README.ko.md LICENSE \
        "$stage/$name/"
    tar -C "$stage" --owner=0 --group=0 --numeric-owner \
        -czf "dist/$name.tar.gz" "$name"
    archives="$archives $name.tar.gz"
fi

if [ "$build_windows" = 1 ]; then
    name="synergy-middle-v$version-x86_64-windows"
    target_dir=target/docker-windows
    log="$target_dir/build.log"
    mkdir -p "$target_dir"
    echo "== building $win_image from scripts/Dockerfile.windows"
    if ! docker build -q -t "$win_image" -f scripts/Dockerfile.windows scripts; then
        echo "cannot build $win_image" >&2
        failed="$failed windows"
    else
        echo "== building $name (log: $log)"
        if in_docker "$win_image" env CARGO_TARGET_DIR="/src/$target_dir" \
            cargo build --release --locked --target "$win_target" >"$log" 2>&1; then
            mkdir -p "$stage/$name"
            cp "$target_dir/$win_target/release/synergy-middle.exe" install.ps1 \
                contrib/config.example.yaml contrib/synergy-middle.ico scripts/trace-summary.py \
                README.md README.ko.md LICENSE "$stage/$name/"
            rm -f "dist/$name.zip"
            # shellcheck disable=SC2016
            in_docker "$win_image" sh -c 'cd "$1" && zip -q -r -X "/src/dist/$2.zip" "$2"' \
                sh "$stage" "$name"
            archives="$archives $name.zip"
        else
            echo "Windows build failed:" >&2
            if grep -q '^error' "$log"; then
                grep -A 15 '^error' "$log" | head -n 80 >&2
            else
                tail -n 40 "$log" >&2
            fi
            echo "full log: $log" >&2
            failed="$failed windows"
        fi
    fi
fi

if [ -n "$archives" ]; then
    for a in $archives; do
        echo "dist/$a"
    done
    # List every archive of this version in dist/, not only the ones built
    # now, so building one target does not drop the other's checksum.
    (
        cd dist
        for a in "synergy-middle-v$version-x86_64-linux.tar.gz" \
            "synergy-middle-v$version-x86_64-windows.zip"; do
            if [ -f "$a" ]; then
                sha256sum "$a"
            fi
        done
    ) >dist/SHA256SUMS
    cat dist/SHA256SUMS
fi

if [ -n "$failed" ]; then
    echo "failed:$failed" >&2
    exit 1
fi
