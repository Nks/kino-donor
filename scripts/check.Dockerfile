FROM rust:1.88.0-alpine3.21
RUN apk add --no-cache musl-dev gcc ffmpeg python3 \
    && rustup component add rustfmt clippy \
    && mkdir -p /src /cargo /target \
    && chown -R 1000:1000 /src /cargo /target
USER 1000:1000
WORKDIR /src
ENV CARGO_HOME=/cargo CARGO_TARGET_DIR=/target
