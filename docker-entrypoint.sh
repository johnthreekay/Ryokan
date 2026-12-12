#!/bin/sh
# Ryokan Docker entrypoint.
#
# Started as root (the default), it gives Ryokan's data directory
# (RYOKAN_DATA_DIR, /data by default) to the user and group that the
# PUID and PGID environment variables name, then drops to them with gosu
# and execs the Ryokan binary. This is the linuxserver.io PUID/PGID
# convention used by the Sonarr/Radarr/Jellyfin ecosystem, so files
# written by Ryokan's post-processor share ownership with the rest of a
# typical *arr stack.
#
# Started as another user (`--user`, compose `user:`), it changes no
# ownership, since it can't: it checks that the data directory is
# writable and execs the binary as that user. PUID and PGID then mean
# nothing.
#
# The ids are used as numbers, so nothing here has to write outside the
# data directory and the container also starts with a read-only root
# filesystem. Where /etc can be written, the ids still get the `ryokan`
# name the user this script used to create gave them.

set -e

is_blank() {
    [ -z "$(printf '%s' "$1" | tr -d '[:space:]')" ]
}

RUN_UID="$(id -u)"
RUN_GID="$(id -g)"

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"

if [ "$RUN_UID" = 0 ]; then
    # Numeric ids only: anything else would reach chown / gosu as a name
    # the image has no passwd entry for. 0 runs Ryokan as root, which
    # works but drops the privilege separation this entrypoint exists
    # for, so say so.
    case "$PUID$PGID" in
        *[!0-9]*|'')
            echo "Error: PUID and PGID must be numeric (got PUID=$PUID PGID=$PGID)." >&2
            exit 1
            ;;
    esac
    if [ "$PUID" = "0" ] || [ "$PGID" = "0" ]; then
        echo "Warning: PUID or PGID is 0, so Ryokan runs as root. Set them to the owner of your media and download folders instead." >&2
    fi
fi

# --- UMASK ---
# The permissions Ryokan leaves off the files and folders it creates in
# the library (linuxserver.io's variable): 002 keeps them writable by
# the group. Checked here, set just before the binary starts so the
# folders this script makes are not affected.
UMASK_VALUE="${UMASK:-}"
if is_blank "$UMASK_VALUE"; then
    UMASK_VALUE=""
else
    case "$UMASK_VALUE" in
        *[!0-7]* | ?????*)
            # Images before 2.5.0 ignored UMASK, so a compose file may
            # already carry a value this can't use. Say so and start
            # with the default, as they did, rather than not start.
            echo "Warning: UMASK=$UMASK is not an octal mode such as 022 or 002, so it is ignored." >&2
            UMASK_VALUE=""
            ;;
    esac
fi

# --- Data directory ---
# Ryokan's own state. Only this directory is chowned: with
# RYOKAN_DATA_DIR=/config, a /data mount is someone else's media
# filesystem and must be left alone.
#
# Resolved here exactly as the binary would resolve it, then exported,
# so the folder that gets chowned is the folder Ryokan uses:
#   - blank or whitespace-only counts as unset (`paths::env_nonblank`),
#     so `RYOKAN_DATA_DIR=` in compose means /data, not CWD-relative
#     `data` (/app/data, which Ryokan's user can't write);
#   - a relative path resolves against the working directory (/app).
DATA_DIR="${RYOKAN_DATA_DIR:-}"
if is_blank "$DATA_DIR"; then
    DATA_DIR=/data
fi
case "$DATA_DIR" in
    /*) ;;
    *) DATA_DIR="$(pwd)/$DATA_DIR" ;;
esac
if ! mkdir -p "$DATA_DIR" 2>/dev/null; then
    echo "Error: can't create $DATA_DIR (running as uid $RUN_UID). Mount a volume or a folder there." >&2
    exit 1
fi
# `realpath -s` normalizes trailing slashes, `.` and `..` without
# expanding symlinks, like a logical `cd && pwd`, but never enters the
# directory: a 0700 folder owned by PUID refuses `cd` to a root without
# CAP_DAC_OVERRIDE (cap_drop: ALL) or behind NFS root_squash.
DATA_DIR="$(realpath -s "$DATA_DIR")"
# A recursive chown of the container root (which would include every
# media mount) or of the app itself is never meant. Compared after
# resolving symlinks so `//`, `/data/..` or a link to / can't slip past.
DATA_DIR_REAL="$(realpath "$DATA_DIR")"
case "$DATA_DIR_REAL" in
    / | /app | /app/static)
        echo "RYOKAN_DATA_DIR=${RYOKAN_DATA_DIR} resolves to $DATA_DIR_REAL, which is not allowed. Point it at a dedicated directory such as /config." >&2
        exit 1
        ;;
esac
export RYOKAN_DATA_DIR="$DATA_DIR"

# The per-path variables still override single paths, but only the data
# directory is chowned. Pointing them elsewhere without moving
# RYOKAN_DATA_DIR (the pre-#259 workaround) leaves their folders with
# whatever owner they have and still chowns the data directory, which
# may be a shared media mount.
warn_outside_data_dir() {
    # $1: variable name, $2: the path it names
    is_blank "$2" && return 0
    case "$2" in
        "$DATA_DIR" | "$DATA_DIR"/*) return 0 ;;
    esac
    echo "Warning: $1 points outside RYOKAN_DATA_DIR ($DATA_DIR). Only $DATA_DIR is chowned, and it still is. To keep Ryokan's state somewhere else, set RYOKAN_DATA_DIR to that folder and remove $1." >&2
}
db_path="${DATABASE_URL:-}"
db_path="${db_path#sqlite://}"
db_path="${db_path#sqlite:}"
db_path="${db_path%%\?*}"
warn_outside_data_dir DATABASE_URL "$db_path"
warn_outside_data_dir RYOKAN_KEY_FILE_PATH "${RYOKAN_KEY_FILE_PATH:-}"
warn_outside_data_dir RYOKAN_MEDIA_CACHE_DIR "${RYOKAN_MEDIA_CACHE_DIR:-}"
warn_outside_data_dir RYOKAN_ANIBRIDGE_CACHE_DIR "${RYOKAN_ANIBRIDGE_CACHE_DIR:-}"

# --- Temporary files ---
# With a read-only root filesystem and no tmpfs on /tmp, SQLite and
# anything else that wants a temporary file has nowhere to put it. Give
# them a folder in the data directory. A writable /tmp is left alone.
tmp_is_writable() {
    # Asked as the user Ryokan runs as: root can write a /tmp that user
    # can't (a tmpfs mounted with mode=755).
    if [ "$RUN_UID" = 0 ]; then
        gosu "$PUID:$PGID" test -w /tmp 2>/dev/null
    else
        [ -w /tmp ]
    fi
}
if is_blank "${TMPDIR:-}" && ! tmp_is_writable; then
    if mkdir -p "$DATA_DIR/tmp" 2>/dev/null; then
        export TMPDIR="$DATA_DIR/tmp"
    fi
fi

# The ids may have no passwd entry to look a home directory up in:
# point HOME at the one folder Ryokan's user may write, which is where
# the `ryokan` user this script used to create had its home.
export HOME="$DATA_DIR"

private_data_dir() {
    # Only Ryokan's user may enter its data directory: it holds the
    # database (credentials, session hashes), the encryption key and
    # backups. A user that may not chmod the folder (NFS root_squash,
    # cap_drop without CAP_FOWNER, a folder someone else owns) warns
    # instead of crash-looping the container.
    if [ "$(stat -c %a "$DATA_DIR" 2>/dev/null)" != 700 ] && ! chmod 700 "$DATA_DIR" 2>/dev/null; then
        echo "Warning: couldn't make $DATA_DIR private to Ryokan's user. Run chmod 700 on that folder on the host, or other users there can read the database and the encryption key." >&2
    fi
}

# --- Started as another user ---
if [ "$RUN_UID" != 0 ]; then
    # Said only to someone who set them: 1000 is the image's own value.
    if { [ "$PUID" != 1000 ] && [ "$PUID" != "$RUN_UID" ]; } || { [ "$PGID" != 1000 ] && [ "$PGID" != "$RUN_GID" ]; }; then
        echo "Note: the container was started as $RUN_UID:$RUN_GID, so PUID=$PUID and PGID=$PGID are not used." >&2
    fi
    # Nothing here can fix ownership, so find out now, with the fix in
    # the message, rather than from a database error a moment later.
    probe="$DATA_DIR/.ryokan-write-test.$$"
    if ! ( : > "$probe" ) 2>/dev/null; then
        echo "Error: $DATA_DIR is not writable by $RUN_UID:$RUN_GID, the user this container was started as. Give that user the folder or volume mounted there (for a folder on the host: chown -R $RUN_UID:$RUN_GID on it). Or start the container without a user set, and PUID and PGID take care of it." >&2
        exit 1
    fi
    rm -f "$probe"
    # The folder can be writable while what is in it is not (a chown
    # without -R), and the database would say so far less clearly.
    # Only the files at their default places: one a variable moved
    # away, or stands in for, is not this folder's to judge.
    if is_blank "${DATABASE_URL:-}" && [ -e "$DATA_DIR/ryokan.db" ] && ! { [ -r "$DATA_DIR/ryokan.db" ] && [ -w "$DATA_DIR/ryokan.db" ]; }; then
        echo "Error: $DATA_DIR/ryokan.db can't be read and written by $RUN_UID:$RUN_GID, the user this container was started as. Give that user everything in the folder: chown -R $RUN_UID:$RUN_GID on it." >&2
        exit 1
    fi
    if is_blank "${RYOKAN_ENCRYPTION_KEY:-}" && is_blank "${RYOKAN_KEY_FILE_PATH:-}" && [ -e "$DATA_DIR/.ryokan-key" ] && ! [ -r "$DATA_DIR/.ryokan-key" ]; then
        echo "Error: $DATA_DIR/.ryokan-key can't be read by $RUN_UID:$RUN_GID, the user this container was started as. Give that user everything in the folder: chown -R $RUN_UID:$RUN_GID on it." >&2
        exit 1
    fi
    if [ "$RUN_GID" = 0 ]; then
        echo "Warning: the container was started as user $RUN_UID in group 0 (root), which is what Docker gives a user named without a group. Name the group too (user: \"uid:gid\"), or what Ryokan creates belongs to group root." >&2
    fi
    private_data_dir
    if [ -n "$UMASK_VALUE" ]; then
        umask "$UMASK_VALUE"
    fi
    exec "$@"
fi

# --- A name for the ids ---
# `whoami` in a custom script, `docker exec -u ryokan` and `ls -l` had a
# `ryokan` user to go by. Keep that where /etc can be written, by adding
# the two lines useradd and groupadd used to. Nothing depends on them:
# a read-only root filesystem has neither.
case "$DATA_DIR" in
    *:* | *'
'*) ;;  # no home directory a passwd line can hold
    *)
        if [ -w /etc/passwd ] && ! getent passwd "$PUID" >/dev/null 2>&1 && ! getent passwd ryokan >/dev/null 2>&1; then
            echo "ryokan:x:$PUID:$PGID:Ryokan:$DATA_DIR:/usr/sbin/nologin" >> /etc/passwd
        fi
        ;;
esac
if [ -w /etc/group ] && ! getent group "$PGID" >/dev/null 2>&1 && ! getent group ryokan >/dev/null 2>&1; then
    echo "ryokan:x:$PGID:" >> /etc/group
fi

# --- Data directory ownership ---
# Only touch files that aren't already correctly owned. On a warm start
# this is a no-op scan; on a PUID change it quietly re-chowns everything.
# The user-mounted /downloads and /media/* paths are intentionally left
# alone — those belong to the host. A fresh named volume at a path the
# image doesn't ship (e.g. /srv/ryokan) arrives root-owned, hence the
# mkdir above + chown rather than relying on the image's own /data.
# `chown -h`: a symlink is re-owned itself, never its target. Plain
# chown followed links, so a link planted in the data dir (a restored
# archive, another container sharing the volume) had its target, say
# /etc/passwd, chowned to Ryokan's user by this root process on a PUID
# change.
find "$DATA_DIR" \! -user "$PUID" -exec chown -h "$PUID:$PGID" {} + 2>/dev/null || true
private_data_dir

if [ -n "$UMASK_VALUE" ]; then
    umask "$UMASK_VALUE"
fi
# gosu sets HOME itself, to / for an id with no passwd entry, so it is
# put back on the way through.
exec gosu "$PUID:$PGID" env HOME="$DATA_DIR" "$@"
