# Base images are pinned by digest (multi-arch index, so amd64 and
# arm64 alike); the tag only says what the digest is. Dependabot's
# docker updates bump the digest. A tag alone is whatever the registry
# serves at build time.

# Build stage
FROM rust:1-trixie@sha256:223cc32ddca8f3ee90c436dbc94b6b5f052ea7f9653c5201e9612f08ad7d21b8 AS builder

WORKDIR /app

# Cache dependency builds: copy manifests first, build deps, then copy source.
# `--locked`: build exactly what Cargo.lock names (its checksums
# included), and fail rather than resolve anything newer.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs
RUN cargo build --release --locked

# Now copy the real source and build.
# static/ is needed at compile time: src/handlers/settings.rs uses
# include_str!("../../static/default_custom_formats.json") to embed the
# bundled CF defaults into the binary.
COPY src/ src/
COPY templates/ templates/
COPY static/ static/
RUN touch src/main.rs && cargo build --release --locked

# ffprobe stage. Source classification shells out to `ffprobe`
# (services::source_ffprobe), and Debian's ffmpeg package would add
# ~470 MB of codec libraries for it. This builds a ~4 MB static ffprobe
# cut down to the fields that layer reads: demuxers for every extension
# post-processing imports (mkv/webm, mp4/m4v, avi, wmv, flv, ts), the
# codec parsers, and the video decoders, which fill in `pix_fmt` (the
# bit-depth signal). Audio and subtitle codec names come from the
# container, so no audio or subtitle decoders. zlib covers mkv tracks
# compressed with it (older mkvmerge did that to subtitles by default).
# -static so the binary needs nothing from the runtime image; it runs
# once here so each native CI runner (amd64 and arm64) executes it.
#
# To update: bump FFMPEG_VERSION and set FFMPEG_SHA256 to the sha256 of
# that release tarball, after checking its .asc signature against
# FFmpeg's release key (https://ffmpeg.org/download.html#releases).
# A new importable extension needs its demuxer added to the list.
FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2 AS ffprobe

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
FROM debian:trixie-slim@sha256:a72b4433de1cf7d6bae0c4cee74d0547f58601a643b3375f070c51600d63b6b2

# ca-certificates: outbound HTTPS to AniList / Jikan / Kitsu / Nyaa.
# curl:            for custom scripts (#288), which have no other way to
#                  reach the network, and for compose files that check
#                  health with it. The image's own HEALTHCHECK below no
#                  longer needs it.
# gosu:            drops privileges from root to PUID:PGID in the entrypoint.
# tini:            the container's first process; see ENTRYPOINT below.
# The entrypoint hands gosu the ids as numbers and runs no useradd
# (which is what lets the root filesystem be read-only), so `passwd` is
# no longer listed; it is part of the base image either way.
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

# A new named volume takes its owner and mode from the image's folder.
# Owned by the default PUID:PGID, a fresh `ryokan-data:/data` volume is
# writable by a container started with `--user 1000:1000`, which can't
# chown it. /config is the other place the docs keep Ryokan's state
# (RYOKAN_DATA_DIR=/config). Started as root, the entrypoint sets both
# owner and mode on whichever is in use anyway.
RUN mkdir -p /data /config && chown 1000:1000 /data /config && chmod 700 /data /config

# Ryokan's own state (SQLite database, encryption key, artwork and
# anibridge caches, default backup folder) lives under this one
# directory (#259). Set it to e.g. /config and mount a volume there to
# free /data for a shared media / downloads mount; the entrypoint
# creates and chowns whichever directory this names. The per-path
# variables (DATABASE_URL, RYOKAN_KEY_FILE_PATH, RYOKAN_MEDIA_CACHE_DIR,
# RYOKAN_ANIBRIDGE_CACHE_DIR) still override single paths, but the
# image no longer sets them: an image-level value would pin that path
# to /data no matter what RYOKAN_DATA_DIR says. The derived defaults
# are the paths those variables used to name, so existing installs
# resolve to the same files.
ENV RYOKAN_DATA_DIR=/data
ENV LISTEN_ADDR=0.0.0.0:8978
ENV RUST_LOG=ryokan=info
# The user and group Ryokan runs as when the container starts as root.
# Override via -e PUID=... / PGID=... to match the ownership of
# host-mounted media and download directories. Started with `--user`,
# the container runs as that user and these are not used.
ENV PUID=1000
ENV PGID=1000

EXPOSE 8978

# start-period covers cold first-boot work before axum::serve binds:
# `models::migrate` (idempotent ALTER TABLEs across the schema),
# `bcrypt::warm_timing_equalizer` spawn_blocking, `rebuild_clients_cache`,
# optional Jellyfin client init. 10s was tight on a cold-data ARM64
# first-run; 30s matches the CI smoke-test poll budget.
# The binary probes itself (`services::healthcheck`): `/login` on
# LISTEN_ADDR over loopback, healthy on any status below 400, as
# `curl -f` judged it. A fresh install answers 303 to `/setup`. Unlike
# `curl http://localhost:8978/login` it follows a changed LISTEN_ADDR.
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s --retries=3 \
    CMD ["/app/ryokan", "--healthcheck"]

# tini is PID 1, and Ryokan (the entrypoint script execs into it) is its
# one child. A custom script (#288) can leave a process behind when it
# exits; a process whose parent is gone is handed to PID 1, and Ryokan
# as PID 1 never waited for those, so each stayed in the process table
# as a zombie. tini waits for them, and passes SIGTERM on to Ryokan,
# which stops in order (`services::shutdown`). `-s` keeps that working,
# without a warning on every start, for someone who also runs the
# container with `--init`, where Docker's own init is PID 1.
ENTRYPOINT ["/usr/bin/tini", "-s", "--", "/usr/local/bin/docker-entrypoint.sh"]
CMD ["/app/ryokan"]
