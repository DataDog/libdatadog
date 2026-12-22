
FROM registry.ddbuild.io/images/benchmarking-platform-tools-ubuntu:latest

ARG RUST_VERSION=1.87.0

# Install build dependencies for native crates (e.g. libunwind requires autoreconf)
RUN apt-get update \
    && apt-get -y install --no-install-recommends autoconf automake libtool \
    && apt-get -y clean \
    && rm -rf /var/lib/apt/lists/*

# Install rust
RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain ${RUST_VERSION}

ARG SCCACHE_VERSION=0.17.0
ARG SCCACHE_SHA256_X86=67c4a96dd237c1f518f6b36083f270f9976d516f1e57fce891755ea782e50006
ARG SCCACHE_SHA256_ARM=821a86343191aa1cbab74bd42f9e93c9a63bf85e4742945f40d3ae84193c1c77
RUN MARCH="$(uname -m)" \
    && if [ "$MARCH" = aarch64 ]; then SHA256="$SCCACHE_SHA256_ARM"; else SHA256="$SCCACHE_SHA256_X86"; fi \
    && DIR="sccache-v${SCCACHE_VERSION}-${MARCH}-unknown-linux-musl" \
    && curl --proto '=https' --tlsv1.2 -fsSLO \
         "https://github.com/mozilla/sccache/releases/download/v${SCCACHE_VERSION}/${DIR}.tar.gz" \
    && printf '%s  %s.tar.gz\n' "$SHA256" "$DIR" > /tmp/sccache.sha256 \
    && sha256sum --check --strict /tmp/sccache.sha256 \
    && tar xf "${DIR}.tar.gz" --strip-components=1 -C /usr/local/bin "${DIR}/sccache" \
    && rm "${DIR}.tar.gz" /tmp/sccache.sha256 \
    && sccache --version

# Add cargo to PATH
ENV PATH="/root/.cargo/bin:${PATH}"
