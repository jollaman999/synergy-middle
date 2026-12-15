#!/bin/sh
# Builds the release archives in dist/. Needs docker with BuildKit.
# The binaries come from the Dockerfile at the top of the repo:
#   linux-x86_64, linux-aarch64:  built in an old Debian image (glibc 2.31) so
#                     the binaries also run on older distributions; fails if
#                     one needs a newer glibc.
#   windows-x86_64:   cross-built with mingw-w64.
#   windows-aarch64:  cross-built with llvm-mingw.
# A failed target is reported and the other archives are still written; the
# script then exits with 1.
set -eu

all="linux-x86_64 linux-aarch64 windows-x86_64 windows-aarch64"

usage() {
    echo "usage: $0 [target...]    (default: all four)"
    echo "  targets: $all"
    echo "  linux, windows, x86_64 and aarch64 pick the two that match"
}

cd "$(dirname "$0")/.."
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
# The commit the info window shows; .git stays out of the docker build.
commit=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)
stage=target/release-stage

selected=" "
for arg in "$@"; do
    case $arg in
    linux-x86_64 | linux-aarch64 | windows-x86_64 | windows-aarch64)
        selected="$selected$arg "
        ;;
    linux | windows) selected="$selected$arg-x86_64 $arg-aarch64 " ;;
    x86_64 | aarch64) selected="${selected}linux-$arg windows-$arg " ;;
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
[ $# -gt 0 ] || selected=" $all "

in_docker() {
    image=$1
    shift
    docker run --rm \
        -u "$(id -u):$(id -g)" \
        -v "$PWD":/src -w /src \
        -e CARGO_HOME=/src/target/cargo-home \
        "$image" "$@"
}

# archive_name TARGET: linux-aarch64 -> synergy-middle-v<version>-aarch64-linux.tar.gz
archive_name() {
    case $1 in
    linux-*) echo "synergy-middle-v$version-${1#linux-}-linux.tar.gz" ;;
    windows-*) echo "synergy-middle-v$version-${1#windows-}-windows.zip" ;;
    esac
}

# report_failure TARGET LOG: the errors from a failed docker build.
report_failure() {
    echo "$1 build failed:" >&2
    if grep -qE 'error(\[|:)' "$2"; then
        grep -E -A 15 'error(\[|:)' "$2" | head -n 80 >&2
    else
        tail -n 40 "$2" >&2
    fi
    echo "full log: $2" >&2
}

# build TARGET: the binary from the Dockerfile stage TARGET, into
# target/docker-TARGET, packed into dist/. Returns 1 if anything fails.
build() {
    target=$1
    archive=$(archive_name "$target")
    name=${archive%.tar.gz}
    name=${name%.zip}
    out=target/docker-$target
    log="$out/build.log"
    mkdir -p "$out"
    rm -f "$out/synergy-middle" "$out/synergy-middle.exe" "dist/$archive"

    case $target in
    windows-*)
        # The toolchain image also holds zip for packing the archive.
        image=synergy-middle-build-$target:local
        echo "== building $image (docker build --target $target-toolchain)"
        if ! docker build -q --target "$target-toolchain" -t "$image" . >"$log" 2>&1; then
            report_failure "$target toolchain" "$log"
            return 1
        fi
        ;;
    esac

    echo "== building $name (docker build --target $target, log: $log)"
    if ! docker build --progress=plain --build-arg SYNERGY_MIDDLE_COMMIT="$commit" \
        --target "$target" -o "$out" . >"$log" 2>&1; then
        report_failure "$target" "$log"
        return 1
    fi

    mkdir -p "$stage/$name"
    case $target in
    linux-*)
        cp "$out/synergy-middle" install.sh contrib/config.example.yaml \
            contrib/synergy-middle.service contrib/synergy-middle.desktop \
            contrib/synergy-middle-settings.desktop contrib/synergy-middle.svg \
            scripts/trace-summary.py README.md README.ko.md LICENSE "$stage/$name/" ||
            return 1
        tar -C "$stage" --owner=0 --group=0 --numeric-owner \
            -czf "dist/$archive" "$name" || return 1
        ;;
    windows-*)
        cp "$out/synergy-middle.exe" install.ps1 \
            contrib/config.example.yaml contrib/synergy-middle.ico scripts/trace-summary.py \
            README.md README.ko.md LICENSE "$stage/$name/" || return 1
        # shellcheck disable=SC2016
        in_docker "$image" sh -c 'cd "$1" && zip -q -r -X "/src/dist/$2" "$3"' \
            sh "$stage" "$archive" "$name" || return 1
        ;;
    esac
}

rm -rf "$stage"
mkdir -p dist "$stage"
archives=""
failed=""

for target in $all; do
    case $selected in
    *" $target "*) ;;
    *) continue ;;
    esac
    if build "$target"; then
        archives="$archives $(archive_name "$target")"
    else
        failed="$failed $target"
    fi
done

for a in $archives; do
    echo "dist/$a"
done
# List every archive of this version in dist/, not only the ones built
# now, so building one target does not drop the others' checksums.
(
    cd dist
    for target in $all; do
        a=$(archive_name "$target")
        if [ -f "$a" ]; then
            sha256sum "$a"
        fi
    done
) >dist/SHA256SUMS
if [ -s dist/SHA256SUMS ]; then
    cat dist/SHA256SUMS
else
    rm -f dist/SHA256SUMS
fi

if [ -n "$failed" ]; then
    echo "failed:$failed" >&2
    exit 1
fi
