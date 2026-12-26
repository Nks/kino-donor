# syntax=docker/dockerfile:1
#
# ffmpeg stage: static, minimal ffmpeg/ffprobe for linux/amd64 and
# linux/arm64. The only parsers of untrusted media in the container.
# ffprobe/ffmpeg read input from stdin through the fd: protocol
# (-fd 0 -i fd: -protocol_whitelist fd) and nothing else.

FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf AS ffmpeg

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

# Static PIE where the toolchain allows it; musl 1.2.6 supports it, so the
# probe succeeds and -pie/-fPIE are used. Falls back to plain static.
RUN if printf 'int main(void){return 0;}\n' > /tmp/sp.c && gcc -static-pie -O2 -o /tmp/sp /tmp/sp.c 2>/dev/null; then \
      PIE_CFLAG="-fPIE"; PIE_LDFLAGS="-pie"; \
    else \
      PIE_CFLAG=""; PIE_LDFLAGS=""; \
    fi; \
    ./configure \
      --prefix=/usr/local \
      --disable-everything \
      --disable-network \
      --disable-autodetect \
      --disable-gpl \
      --disable-nonfree \
      --disable-doc \
      --disable-ffplay \
      --disable-avdevice \
      --disable-x86asm \
      --enable-static \
      --disable-shared \
      --enable-zlib \
      --enable-protocol=fd,file,pipe \
      --enable-demuxer=matroska,mov,avi,mpegts,srt,ass,webvtt \
      --enable-parser=h264,hevc,av1,vp9,vp8,mpeg4video,mpegvideo,vc1 \
      --enable-decoder=h264,hevc,av1,vp9,vp8,mpeg4,mpeg2video,vc1,aac,mp3float,pcm_s16le,pcm_s16be,pcm_u8,vorbis,opus,flac,ac3,eac3,dca,subrip,ass,ssa,webvtt,movtext,text \
      --enable-encoder=srt,ass,ssa,webvtt,movtext,text \
      --enable-muxer=srt,ass,webvtt \
      --extra-cflags="-O2 -D_FORTIFY_SOURCE=2 -fstack-protector-strong ${PIE_CFLAG}" \
      --extra-ldflags="-Wl,-z,relro,-z,now ${PIE_LDFLAGS}" \
 && make -j"$(nproc 2>/dev/null || echo 4)" \
 && make install \
 && strip /usr/local/bin/ffmpeg /usr/local/bin/ffprobe \
 && install -d /usr/local/share/licenses/ffmpeg \
 && cp COPYING.LGPLv2.1 /usr/local/share/licenses/ffmpeg/

# Build-time corpus test: Alpine's full ffmpeg generates a corpus, the
# binaries built above probe and extract it through the fd: protocol.
FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf AS ffmpeg-test

RUN apk add --no-cache ffmpeg mkvtoolnix coreutils

COPY --from=ffmpeg /usr/local/bin/ffmpeg /usr/local/bin/ffprobe /opt/kino/
COPY tests/image/ffmpeg-corpus.sh /tests/ffmpeg-corpus.sh

ENV KINO_FFMPEG=/opt/kino/ffmpeg KINO_FFPROBE=/opt/kino/ffprobe

RUN sh /tests/ffmpeg-corpus.sh
