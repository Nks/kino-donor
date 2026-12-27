# hadolint global ignore=DL3018 # Alpine deletes old package versions, so a pinned one would soon break the build.
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS ffmpeg

SHELL ["/bin/ash", "-o", "pipefail", "-c"]

# ffmpeg.org publishes PGP signatures only; the 9.1 tarball was verified
# against the FFmpeg release signing key
# (FCF9 86EA 15E6 E293 A564 4F10 B432 2F04 D676 58D8) before pinning this hash.
ARG FFMPEG_VERSION=9.1
ARG FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

RUN apk add --no-cache build-base curl zlib-dev zlib-static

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

FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS ffmpeg-test

RUN apk add --no-cache ffmpeg mkvtoolnix coreutils binutils

COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /opt/kino/
COPY tests/image/ffmpeg-corpus.sh /tests/ffmpeg-corpus.sh

ENV KINO_FFMPEG=/opt/kino/ffmpeg KINO_FFPROBE=/opt/kino/ffprobe

RUN sh /tests/ffmpeg-corpus.sh

# Build natively for each target platform. Alpine's host target is the
# corresponding musl target and links the final binary statically.
FROM rust:1.100.1-alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS rust

SHELL ["/bin/ash", "-o", "pipefail", "-c"]

ENV CARGO_TARGET_DIR=/target

RUN apk add --no-cache build-base jq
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
    cargo build --release --locked \
 && cp /target/release/kino-donor /kino-donor \
 && chmod 0755 /kino-donor \
 && mkdir -p /licenses/rust \
 && if [ -f /src/LICENSE ]; then cp /src/LICENSE /licenses/MIT; fi \
 && host=$(rustc -vV | awk '/^host:/ { print $2 }') \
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

FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS rootfs

# Alpine's musl package has no licence file; the text is in its source archive.
ADD --checksum=sha256:d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a https://distfiles.alpinelinux.org/distfiles/v3.25/musl-1.2.6.tar.gz /musl.tar.gz

# No sticky bit on /state: after a change of user: the agent has to replace the files of the old user.
RUN install -d -m 0777 /out/state \
 && install -d -m 1777 /out/tmp \
 && install -d /out/licenses/musl \
 && tar -xzOf /musl.tar.gz musl-1.2.6/COPYRIGHT > /out/licenses/musl/COPYRIGHT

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

USER 65532:65532
ENTRYPOINT ["/kino-donor"]
CMD ["run"]
HEALTHCHECK --interval=60s --start-period=120s CMD ["/kino-donor", "healthcheck"]
