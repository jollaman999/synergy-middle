# Build-only image. Each export stage holds just the binary:
#   docker build --target linux-x86_64 -o dist/out .     -> dist/out/synergy-middle
#   docker build --target linux-aarch64 -o dist/out .    -> dist/out/synergy-middle
#   docker build --target windows-x86_64 -o dist/out .   -> dist/out/synergy-middle.exe
#   docker build --target windows-aarch64 -o dist/out .  -> dist/out/synergy-middle.exe
# linux and windows are other names for linux-x86_64 and windows-x86_64.
# The Linux binaries are built on Debian bullseye (glibc 2.31) so they also run
# on older distributions; the build fails if one needs a newer glibc.
# linux-aarch64 is cross-built with Debian's gcc-aarch64-linux-gnu. The
# Windows binaries are built on bookworm: windows-x86_64 with mingw-w64,
# whose binutils 2.40 reads the -exclude-symbols directives LLVM writes
# (bullseye's 2.35 warns "corrupt .drectve at end of def file"), and
# windows-aarch64 with llvm-mingw (aarch64-pc-windows-gnullvm), which needs
# glibc 2.34.
# Every target has a C compiler and archiver set up for crates with C or
# assembly in them.
# --build-arg SYNERGY_MIDDLE_COMMIT=<commit> names the commit in the info
# window; .git stays out of the build, so without it the window says unknown.
# Needs BuildKit (the default builder since Docker 23) for the cache mounts.

ARG RUST_IMAGE=rust:1.97.1-bullseye
ARG WINDOWS_RUST_IMAGE=rust:1.97.1-bookworm
# https://github.com/mstorsjo/llvm-mingw/releases, the ucrt ubuntu x86_64 tarball.
ARG LLVM_MINGW_VERSION=20261202
ARG LLVM_MINGW_SHA256=a6e2251b0e80035795726afe6b8f5be7c095826ff28434188ce18c4b82f0802b

FROM ${RUST_IMAGE} AS linux-x86_64-build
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

FROM ${RUST_IMAGE} AS linux-aarch64-toolchain
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add aarch64-unknown-linux-gnu
ENV CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc \
    CC_aarch64_unknown_linux_gnu=aarch64-linux-gnu-gcc \
    AR_aarch64_unknown_linux_gnu=aarch64-linux-gnu-ar

FROM linux-aarch64-toolchain AS linux-aarch64-build
ARG MAX_GLIBC=2.31
ARG SYNERGY_MIDDLE_COMMIT=
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=synergy-middle-linux-aarch64-target,sharing=locked,target=/src/target \
    cargo build --release --locked --target aarch64-unknown-linux-gnu \
    && install -D -m 755 target/aarch64-unknown-linux-gnu/release/synergy-middle \
        /out/synergy-middle
RUN set -e; \
    bin=/out/synergy-middle; \
    sysroot=/usr/aarch64-linux-gnu/lib; \
    echo "== libraries $bin needs (in $sysroot, glibc $MAX_GLIBC)"; \
    libs=$(aarch64-linux-gnu-readelf -d "$bin" | sed -n 's/.*(NEEDED).*\[\(.*\)\]$/\1/p'); \
    for lib in $libs; do \
        if [ ! -e "$sysroot/$lib" ]; then \
            echo "$lib not found: $bin does not load on glibc $MAX_GLIBC" >&2; \
            exit 1; \
        fi; \
        echo "$lib"; \
    done; \
    need=$(aarch64-linux-gnu-objdump -T "$bin" | grep -o "GLIBC_[0-9][0-9.]*" | sed "s/^GLIBC_//" | sort -uV | tail -n 1); \
    echo "== needs GLIBC_$need (limit GLIBC_$MAX_GLIBC)"; \
    top=$(printf '%s\n%s\n' "$need" "$MAX_GLIBC" | sort -V | tail -n 1); \
    if [ -z "$need" ] || [ "$top" != "$MAX_GLIBC" ]; then \
        echo "$bin needs glibc $need, newer than $MAX_GLIBC" >&2; \
        exit 1; \
    fi

FROM ${WINDOWS_RUST_IMAGE} AS windows-x86_64-toolchain
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc-mingw-w64-x86-64 zip \
    && rm -rf /var/lib/apt/lists/*
RUN rustup target add x86_64-pc-windows-gnu
ENV CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc \
    AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar

FROM windows-x86_64-toolchain AS windows-x86_64-build
ARG SYNERGY_MIDDLE_COMMIT=
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=synergy-middle-windows-x86_64-bookworm-target,sharing=locked,target=/src/target \
    cargo build --release --locked --target x86_64-pc-windows-gnu \
    && install -D -m 755 target/x86_64-pc-windows-gnu/release/synergy-middle.exe \
        /out/synergy-middle.exe

FROM ${WINDOWS_RUST_IMAGE} AS windows-aarch64-toolchain
ARG LLVM_MINGW_VERSION
ARG LLVM_MINGW_SHA256
RUN apt-get update \
    && apt-get install -y --no-install-recommends xz-utils zip \
    && rm -rf /var/lib/apt/lists/*
RUN set -e; \
    name=llvm-mingw-$LLVM_MINGW_VERSION-ucrt-ubuntu-22.04-x86_64; \
    curl -fsSL -o /tmp/llvm-mingw.tar.xz \
        "https://github.com/mstorsjo/llvm-mingw/releases/download/$LLVM_MINGW_VERSION/$name.tar.xz"; \
    echo "$LLVM_MINGW_SHA256  /tmp/llvm-mingw.tar.xz" | sha256sum -c -; \
    mkdir /opt/llvm-mingw; \
    tar -xJf /tmp/llvm-mingw.tar.xz -C /opt/llvm-mingw --strip-components=1; \
    rm /tmp/llvm-mingw.tar.xz
RUN rustup target add aarch64-pc-windows-gnullvm
ENV PATH=$PATH:/opt/llvm-mingw/bin \
    CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_LINKER=/opt/llvm-mingw/bin/aarch64-w64-mingw32-clang \
    CC_aarch64_pc_windows_gnullvm=/opt/llvm-mingw/bin/aarch64-w64-mingw32-clang \
    AR_aarch64_pc_windows_gnullvm=/opt/llvm-mingw/bin/llvm-ar \
    CARGO_TARGET_AARCH64_PC_WINDOWS_GNULLVM_RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-Wno-unused-command-line-argument"

FROM windows-aarch64-toolchain AS windows-aarch64-build
ARG SYNERGY_MIDDLE_COMMIT=
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,id=synergy-middle-windows-aarch64-target,sharing=locked,target=/src/target \
    cargo build --release --locked --target aarch64-pc-windows-gnullvm \
    && install -D -m 755 target/aarch64-pc-windows-gnullvm/release/synergy-middle.exe \
        /out/synergy-middle.exe

FROM scratch AS windows-aarch64
COPY --from=windows-aarch64-build /out/synergy-middle.exe /

FROM scratch AS windows-x86_64
COPY --from=windows-x86_64-build /out/synergy-middle.exe /

FROM windows-x86_64 AS windows

FROM scratch AS linux-aarch64
COPY --from=linux-aarch64-build /out/synergy-middle /

FROM scratch AS linux-x86_64
COPY --from=linux-x86_64-build /out/synergy-middle /

FROM linux-x86_64 AS linux
