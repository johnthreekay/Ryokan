# Base images are pinned by multi-arch index digest; the tag is only a
# label. Dependabot bumps the digest.

# Build stage
FROM rust:1-trixie@sha256:df62ac7989cb1de3fe91497ed50fdb5148534baafcb75bdabef0a5f7b965f7a2 AS builder

WORKDIR /app

# Build dependencies from the manifests alone so the layer caches.
# `--locked` fails rather than resolve past Cargo.lock. A workspace member
# needs its manifest and a stub too, or cargo refuses to load the root.
COPY Cargo.toml Cargo.lock ./
COPY crates/release-title/Cargo.toml crates/release-title/
RUN mkdir -p src crates/release-title/src \
    && echo 'fn main() {}' > src/main.rs \
    && touch crates/release-title/src/lib.rs
RUN cargo build --release --locked

# static/ is needed at compile time too: include_str! embeds
# default_custom_formats.json and anime-relations.txt. The runtime stage
# copies it again for ServeDir. The `touch` makes the real files newer
# than the stubs: COPY keeps their times, and cargo compares those.
COPY crates/ crates/
COPY src/ src/
COPY templates/ templates/
COPY static/ static/
RUN touch src/main.rs crates/release-title/src/lib.rs && cargo build --release --locked

# ffprobe built from source for services::source_ffprobe: Debian's ffmpeg
# package adds ~470 MB, this is ~4 MB static. It has only what that module
# reads: demuxers for every extension post-processing imports (mkv/webm,
# mp4/m4v, avi, wmv, flv, ts), the codec parsers, and video decoders
# (they fill in `pix_fmt`, the bit-depth signal). Audio and subtitle codec
# names come from the container, so no decoders for those. zlib reads mkv
# tracks compressed with it (old mkvmerge did that to subtitles). The
# final `-version` run checks the binary on each native CI runner.
#
# To update: bump FFMPEG_VERSION and set FFMPEG_SHA256 to the release
# tarball's sha256, after checking its .asc signature against FFmpeg's
# release key (https://ffmpeg.org/download.html#releases). A new
# importable extension needs its demuxer added below.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS ffprobe

ARG FFMPEG_VERSION=9.1
ARG FFMPEG_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    gcc \
    libc6-dev \
    make \
    xz-utils \
    zlib1g-dev

WORKDIR /src
RUN curl -fsSLo ffmpeg.tar.xz "https://ffmpeg.org/releases/ffmpeg-${FFMPEG_VERSION}.tar.xz" \
    && echo "${FFMPEG_SHA256}  ffmpeg.tar.xz" | sha256sum -c - \
    && tar xf ffmpeg.tar.xz --strip-components=1
RUN ./configure \
        --disable-everything --disable-autodetect --disable-doc --disable-debug \
        --disable-network --disable-programs --enable-ffprobe \
        --disable-avdevice --disable-avfilter --disable-swscale --disable-swresample \
        --disable-x86asm --enable-small --enable-zlib \
        --enable-protocol=file \
        --enable-demuxer=matroska,mov,avi,asf,flv,mpegts \
        --enable-parser=h264,hevc,av1,mpegvideo,mpeg4video,vc1,aac,aac_latm,ac3,flac,dca,mlp,opus,mpegaudio,vp8,vp9 \
        --enable-decoder=h264,hevc,av1,mpeg1video,mpeg2video,mpeg4,msmpeg4v3,wmv1,wmv2,wmv3,vc1,vp8,vp9 \
        --extra-ldflags=-static \
    && make -j"$(nproc)" ffprobe \
    && strip ffprobe \
    && ./ffprobe -hide_banner -version > /dev/null

# Runtime stage
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0

# ca-certificates: outbound HTTPS.
# curl:            kept for custom scripts, which have no other way to reach
#                  the network, and for compose files that check health
#                  with it. The image's HEALTHCHECK doesn't use it.
# gosu:            drops from root to PUID:PGID in the entrypoint.
# tini:            PID 1, see ENTRYPOINT.
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    gosu \
    tini \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=builder /app/target/release/ryokan /app/ryokan
COPY --from=ffprobe /src/ffprobe /usr/local/bin/ffprobe
COPY static/ /app/static/
COPY LICENSE /app/LICENSE
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

# A new named volume copies its owner and mode from the image's folder,
# so `--user 1000:1000` (which can't chown) starts on a fresh volume at
# /data or /config.
RUN mkdir -p /data /config && chown 1000:1000 /data /config && chmod 700 /data /config

# All of Ryokan's state lives under this directory. Set it to /config to
# free /data for a shared media mount. Don't set the per-path variables
# (DATABASE_URL, RYOKAN_KEY_FILE_PATH, ...) here: an image-level value
# would pin that path to /data whatever RYOKAN_DATA_DIR says.
ENV RYOKAN_DATA_DIR=/data
ENV LISTEN_ADDR=0.0.0.0:8978
ENV RUST_LOG=ryokan=info
# Who Ryokan runs as when the container starts as root: match the owner
# of the media and download folders. Ignored under `--user`.
ENV PUID=1000
ENV PGID=1000

EXPOSE 8978

# start-period covers first-boot work before the listener binds
# (migrations, the bcrypt warm-up); 10s was too tight on a cold ARM64.
# `--healthcheck` (`services::healthcheck`) asks `/login` on LISTEN_ADDR
# over loopback, healthy below 400 (a fresh install answers 303 to
# `/setup`), and follows a changed LISTEN_ADDR where curl wouldn't.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD ["/app/ryokan", "--healthcheck"]

# tini is PID 1 and Ryokan its one child. A custom script can leave
# orphans behind, and Ryokan as PID 1 never reaps them, so they would pile
# up as zombies. tini reaps them and passes SIGTERM on to Ryokan
# (`services::shutdown`). `-s` (subreaper) keeps this working, without a
# warning, under `--init`, where Docker's init is PID 1.
ENTRYPOINT ["/usr/bin/tini", "-s", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["/app/ryokan"]
