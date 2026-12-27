FROM rust:1.100.1-slim-trixie@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e
RUN apt-get update \
    && apt-get install -y --no-install-recommends busybox-static ffmpeg gcc libc6-dev python3 \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add rustfmt clippy \
    && mkdir -p /src /cargo /target \
    && chown -R 1000:1000 /src /cargo /target \
    && install -o 1000 -g 1000 -m 600 /dev/null /kino-root.db
USER 1000:1000
WORKDIR /src
ENV CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
