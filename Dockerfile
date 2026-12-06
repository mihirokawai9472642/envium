FROM rust:1-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
    gcc-mingw-w64-x86-64 \
    binutils-mingw-w64-x86-64 \
    pkg-config \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_HOME=/cargo \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    CC_x86_64_pc_windows_gnu=x86_64-w64-mingw32-gcc \
    AR_x86_64_pc_windows_gnu=x86_64-w64-mingw32-ar

RUN mkdir -p /cargo/registry /cargo/git /workspace && \
    groupadd --gid 1000 mk && \
    useradd --uid 1000 --gid 1000 --create-home --shell /bin/bash mk && \
    chown -R 1000:1000 /cargo /workspace

RUN rustup component add clippy rustfmt && \
    rustup target add x86_64-pc-windows-gnu && \
    chown -R 1000:1000 /cargo /usr/local/rustup

USER mk
WORKDIR /workspace
