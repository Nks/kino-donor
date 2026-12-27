# hadolint global ignore=DL3018 # Alpine deletes old package versions, so a pinned one would soon break the build.
FROM rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32
RUN apk add --no-cache musl-dev gcc ffmpeg python3 \
    && rustup component add rustfmt clippy \
    && mkdir -p /src /cargo /target \
    && chown -R 1000:1000 /src /cargo /target \
    && install -o 1000 -g 1000 -m 600 /dev/null /kino-root.db \
    && install -d -m 1777 /kino-old-state \
    && install -m 644 /dev/null /kino-old-state/catalog.v1.jsonl
USER 1000:1000
WORKDIR /src
ENV CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
