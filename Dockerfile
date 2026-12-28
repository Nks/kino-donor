# hadolint global ignore=DL3008 # Debian deletes old package versions, so a pinned one would soon break the build.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS ffmpeg

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

# ffmpeg.org publishes PGP signatures only; the 9.1 tarball was verified
# against the FFmpeg release signing key
# (FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8) before pinning this hash.
ARG FFMPEG_VERSION=9.1
ARG FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc libc6-dev make xz-utils zlib1g-dev \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /build
RUN curl -fsSL -o ffmpeg.tar.xz "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
 && echo "${FFMPEG_SHA256}  ffmpeg.tar.xz" | sha256sum -c - \
 && tar -xJf ffmpeg.tar.xz \
 && rm ffmpeg.tar.xz

WORKDIR /build/ffmpeg-${FFMPEG_VERSION}

RUN ./configure \
      --prefix=/usr/local \
      --disable-everything \
      --disable-network \
      --disable-autodetect \
      --disable-iconv \
      --disable-gpl \
      --disable-nonfree \
      --disable-doc \
      --disable-ffplay \
      --disable-avdevice \
      --disable-x86asm \
      --disable-shared \
      --enable-zlib \
      --enable-protocol=fd,file \
      --enable-demuxer=matroska,mov,avi,mpegts \
      --enable-parser=h264,hevc,av1,vp9,vp8,mpeg4video,mpegvideo,aac,mpegaudio,ac3,dca \
      --enable-decoder=movtext,text,subrip,srt \
      --enable-encoder=subrip,srt \
      --enable-muxer=srt,ass,webvtt \
      --extra-cflags="-O2 -D_FORTIFY_SOURCE=2 -fstack-protector-strong -fPIE" \
      --extra-ldflags="-Wl,-z,relro,-z,now -static-pie" \
 && make -j"$(nproc 2>/dev/null || echo 4)" \
 && make install \
 && strip /usr/local/bin/ffmpeg /usr/local/bin/ffprobe \
 && install -d /usr/local/share/licenses/ffmpeg \
 && cp COPYING.LGPLv2.1 /usr/local/share/licenses/ffmpeg/ \
 && printf '%s\n' \
      "Version: ${FFMPEG_VERSION}" \
      "Source URL: https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
      "SHA256: ${FFMPEG_SHA256}" \
      > /usr/local/share/licenses/ffmpeg/SOURCE \
 && /usr/local/bin/ffmpeg -hide_banner -version > /usr/local/share/licenses/ffmpeg/VERSION \
 && /usr/local/bin/ffmpeg -hide_banner -version | awk '/^configuration:/ { sub(/^configuration: /, ""); print "Configure command: ./configure " $0 }' > /usr/local/share/licenses/ffmpeg/CONFIGURE

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS ffmpeg-test

RUN apt-get update \
 && apt-get install -y --no-install-recommends binutils ffmpeg mkvtoolnix \
 && rm -rf /var/lib/apt/lists/*

COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /opt/kino/
COPY tests/image/ffmpeg-corpus.sh /tests/ffmpeg-corpus.sh

ENV KINO_FFMPEG=/opt/kino/ffmpeg KINO_FFPROBE=/opt/kino/ffprobe

RUN sh /tests/ffmpeg-corpus.sh

# Build natively for each target platform, statically linked with glibc.
FROM rust:1.100.1-slim-trixie@sha256:ad7ede69a91f2774ba938f9beeb7971568f056854f269b7be7b27cfb4d72062e AS rust

SHELL ["/bin/bash", "-o", "pipefail", "-c"]

ENV CARGO_TARGET_DIR=/target

RUN apt-get update \
 && apt-get install -y --no-install-recommends gcc jq libc6-dev \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . /src

# The pinned image is the toolchain. With the file in place rustup would
# download the toolchain that it names.
# hadolint ignore=DL3003 # rustc has to run outside the folder of that file.
RUN grep -qxF "channel = \"$(cd / && rustc -V | cut -d ' ' -f 2)\"" rust-toolchain.toml \
      || { echo "rust-toolchain.toml does not name the toolchain of the base image" >&2; exit 1; }; \
    rm rust-toolchain.toml

# hadolint ignore=DL3003,SC2046 # The loop visits every crate, and cp gets the list of its licence files and fails without one.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/usr/local/cargo/git,sharing=locked \
    host=$(rustc -vV | awk '/^host:/ { print $2 }') \
 && RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --locked --target "$host" \
 && cp "/target/$host/release/kino-donor" /kino-donor \
 && chmod 0755 /kino-donor \
 && mkdir -p /licenses/rust \
 && if [ -f /src/LICENSE ]; then cp /src/LICENSE /licenses/MIT; fi \
 && cargo tree -e normal,no-proc-macro --target "$host" --locked --prefix none > /cargo-tree.txt \
 && cargo metadata --format-version 1 --locked --filter-platform "$host" > /cargo-metadata.json \
 && printf 'name\tversion\tlicense\n' > /licenses/third-party.txt \
 && jq -r --rawfile tree /cargo-tree.txt '[$tree | split("\n")[] | select(length > 0) | capture("^(?<name>[^ ]+) v(?<version>[^ ]+)")] as $wanted | .packages[] | select(.name != "kino-donor") | select(. as $package | any($wanted[]; .name == $package.name and .version == $package.version)) | [.name, .version, (.license // "NOASSERTION"), (.manifest_path | rtrimstr("/Cargo.toml"))] | @tsv' /cargo-metadata.json > /crates.unsorted \
 && sort /crates.unsorted > /crates.tsv \
 && cut -f 1-3 /crates.tsv >> /licenses/third-party.txt \
 && cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" /licenses/rust/ \
 && while IFS="$(printf '\t')" read -r name version _ dir; do \
      out="/licenses/crates/$name-$version" \
      && mkdir -p "$out" \
      && cd "$dir" \
      && cp --parents $(find . -type f \( -iname 'licen[cs]e*' -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' -o -iname 'unlicense*' \)) "$out" \
      || { echo "no licence text for $name $version" >&2; exit 1; }; \
    done < /crates.tsv

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979 AS rootfs

# No sticky bit on /state: after a change of user: the agent has to replace the files of the old user.
RUN install -d -m 0777 /out/state \
 && install -d -m 1777 /out/tmp

# Both stages link glibc into their binaries, so its source has to be named.
RUN --mount=type=bind,from=ffmpeg,target=/ffmpeg --mount=type=bind,from=rust,target=/rust \
    version=$(dpkg-query --root=/ffmpeg -W -f '${source:Version}' libc6-dev) \
 && if [ "$version" != "$(dpkg-query --root=/rust -W -f '${source:Version}' libc6-dev)" ]; then \
      echo "the build stages have different versions of glibc: build again with --no-cache" >&2; exit 1; \
    fi \
 && install -D -m 0644 /ffmpeg/usr/share/doc/libc6-dev/copyright /out/licenses/glibc/COPYRIGHT \
 && install -m 0644 /ffmpeg/usr/share/common-licenses/LGPL-2.1 /out/licenses/glibc/COPYING.LGPLv2.1 \
 && install -D -m 0644 /ffmpeg/usr/share/doc/zlib1g-dev/copyright /out/licenses/zlib/COPYRIGHT \
 && printf '%s\n' \
      "Version: ${version}" \
      "Source URL: https://snapshot.debian.org/package/glibc/${version}/" \
      > /out/licenses/glibc/SOURCE

FROM scratch

# The binaries are stripped, so the SBOM takes the crates from Cargo.lock.
ARG BUILDKIT_SBOM_SCAN_CONTEXT=true

LABEL org.opencontainers.image.title="kino-donor" \
      org.opencontainers.image.description="Rust donor agent with restricted media tools" \
      org.opencontainers.image.source="https://github.com/Nks/kino-donor"

COPY --from=rust /kino-donor /kino-donor
COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /usr/local/bin/
COPY --from=ffmpeg /usr/local/share/licenses/ffmpeg/ /licenses/ffmpeg/
COPY --from=rust /licenses/ /licenses/
COPY --from=rootfs /out/ /

# With a fixed value glibc gives freed memory back. By default it raises the value after each large
# block, such as the index of a media database, and then keeps tens of MB.
ENV MALLOC_TRIM_THRESHOLD_=131072

USER 65532:65532
ENTRYPOINT ["/kino-donor"]
CMD ["run"]
HEALTHCHECK --interval=60s --start-period=120s CMD ["/kino-donor", "healthcheck"]
