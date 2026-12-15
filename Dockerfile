# Build-only image. Each export stage holds just the binary:
#   docker build --target linux -o dist/out .     -> dist/out/synergy-middle
#   docker build --target windows -o dist/out .   -> dist/out/synergy-middle.exe
# linux is built on Debian bullseye (glibc 2.31) so the binary also runs on
# older distributions; the build fails if it needs a newer glibc.
# windows is cross-built with mingw-w64.
# --build-arg SYNERGY_MIDDLE_COMMIT=<commit> names the commit in the info
# window; .git stays out of the build, so without it the window says unknown.
# Needs BuildKit (the default builder since Docker 23) for the cache mounts.

ARG RUST_IMAGE=rust:1.97.1-bullseye

FROM ${RUST_IMAGE} AS linux-build
ARG MAX_GLIBC=2.31
ARG SYNERGY_MIDDLE_COMMIT=
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=synergy-middle-linux-target,sharing=locked,target=/src/target \
    cargo build --release --locked \
    && install -D -m 755 target/release/synergy-middle /out/synergy-middle
RUN set -e; \
    bin=/out/synergy-middle; \
    echo "== ldd $bin (glibc $MAX_GLIBC)"; \
    deps=$(ldd "$bin"); \
    echo "$deps"; \
    if echo "$deps" | grep -q "not found"; then \
        echo "$bin does not load on glibc $MAX_GLIBC" >&2; \
        exit 1; \
    fi; \
    need=$(objdump -T "$bin" | grep -o "GLIBC_[0-9][0-9.]*" | sed "s/^GLIBC_//" | sort -uV | tail -n 1); \
    echo "== needs GLIBC_$need (limit GLIBC_$MAX_GLIBC)"; \
    top=$(printf '%s\n%s\n' "$need" "$MAX_GLIBC" | sort -V | tail -n 1); \
    if [ -z "$need" ] || [ "$top" != "$MAX_GLIBC" ]; then \
        echo "$bin needs glibc $need, newer than $MAX_GLIBC" >&2; \
        exit 1; \
    fi

FROM ${RUST_IMAGE} AS windows-toolchain
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc-mingw-w64-x86-64 zip \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-pc-windows-gnu

FROM windows-toolchain AS windows-build
ARG SYNERGY_MIDDLE_COMMIT=
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=synergy-middle-windows-target,sharing=locked,target=/src/target \
    cargo build --release --locked --target x86_64-pc-windows-gnu \
    && install -D -m 755 target/x86_64-pc-windows-gnu/release/synergy-middle.exe \
        /out/synergy-middle.exe

FROM scratch AS windows
COPY --from=windows-build /out/synergy-middle.exe /

FROM scratch AS linux
COPY --from=linux-build /out/synergy-middle /
