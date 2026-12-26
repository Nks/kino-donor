FROM rust:1.100.0-alpine@sha256:8d0e82abfdf9a38071e07cabc5afba4ddbe077631a80e4e742a760c38beadc33
RUN apk add --no-cache musl-dev gcc ffmpeg python3 \
    && rustup component add rustfmt clippy \
    && mkdir -p /src /cargo /target \
    && chown -R 1000:1000 /src /cargo /target \
    && install -o 1000 -g 1000 -m 600 /dev/null /kino-root.db
USER 1000:1000
WORKDIR /src
ENV CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
