#!/bin/sh
# Ryokan Docker entrypoint.
#
# As root (the default): chown the data directory (RYOKAN_DATA_DIR, /data
# by default) to PUID:PGID, the linuxserver.io convention, then exec
# Ryokan under gosu as those ids.
#
# As another user (`--user`, compose `user:`): change no ownership, check
# the data directory is writable, exec as that user. PUID and PGID are
# ignored.
#
# Ids are used as numbers and nothing is written outside the data
# directory, so a read-only root filesystem works.

set -e

is_blank() {
    [ -z "$(printf '%s' "$1" | tr -d '[:space:]')" ]
}

RUN_UID="$(id -u)"
RUN_GID="$(id -g)"

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"

if [ "$RUN_UID" = 0 ]; then
    # Numeric only: a name would reach chown / gosu with no passwd entry.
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
# linuxserver.io's variable for what Ryokan creates in the library (002
# keeps it group-writable). Applied just before the exec so the folders
# this script makes are not affected.
UMASK_VALUE="${UMASK:-}"
if is_blank "$UMASK_VALUE"; then
    UMASK_VALUE=""
else
    case "$UMASK_VALUE" in
        *[!0-7]* | ?????*)
            # Warn and start rather than refuse: older images ignored
            # UMASK, so existing compose files may carry a bad value.
            echo "Warning: UMASK=$UMASK is not an octal mode such as 022 or 002, so it is ignored." >&2
            UMASK_VALUE=""
            ;;
    esac
fi

# --- Data directory ---
# Only this directory is chowned: with RYOKAN_DATA_DIR=/config, /data may
# be a shared media mount and must be left alone.
#
# Resolved as the binary resolves it (`paths::env_nonblank`: blank means
# unset, so /data; relative is against /app), then exported so the
# chowned folder and Ryokan's can't differ.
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
# `realpath -s`, not `cd && pwd`: it never enters the directory, which a
# 0700 folder owned by PUID refuses to root without CAP_DAC_OVERRIDE or
# under NFS root_squash.
DATA_DIR="$(realpath -s "$DATA_DIR")"
# Never recursively chown / (every media mount) or the app. Compared
# after resolving symlinks so `//`, `/data/..` or a link to / can't pass.
DATA_DIR_REAL="$(realpath "$DATA_DIR")"
case "$DATA_DIR_REAL" in
    / | /app | /app/static)
        echo "RYOKAN_DATA_DIR=${RYOKAN_DATA_DIR} resolves to $DATA_DIR_REAL, which is not allowed. Point it at a dedicated directory such as /config." >&2
        exit 1
        ;;
esac
export RYOKAN_DATA_DIR="$DATA_DIR"

# The per-path variables still work, but only the data directory is
# chowned: a path outside it keeps its owner while the data directory
# (possibly a shared media mount) is still chowned.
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
# A read-only root with no tmpfs on /tmp leaves SQLite nowhere for temp
# files, so use a folder in the data directory. A writable /tmp is kept.
tmp_is_writable() {
    # Checked as Ryokan's user: root can write a mode=755 tmpfs it can't.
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

# The ids may have no passwd entry, so HOME is the one folder Ryokan's
# user can write.
export HOME="$DATA_DIR"

private_data_dir() {
    # The data directory holds credentials, session hashes, the
    # encryption key and backups. When chmod isn't allowed (NFS
    # root_squash, no CAP_FOWNER, someone else's folder), warn instead of
    # crash-looping.
    if [ "$(stat -c %a "$DATA_DIR" 2>/dev/null)" != 700 ] && ! chmod 700 "$DATA_DIR" 2>/dev/null; then
        echo "Warning: couldn't make $DATA_DIR private to Ryokan's user. Run chmod 700 on that folder on the host, or other users there can read the database and the encryption key." >&2
    fi
}

# --- Started as another user ---
if [ "$RUN_UID" != 0 ]; then
    # Only when set: 1000 is the image's default.
    if { [ "$PUID" != 1000 ] && [ "$PUID" != "$RUN_UID" ]; } || { [ "$PGID" != 1000 ] && [ "$PGID" != "$RUN_GID" ]; }; then
        echo "Note: the container was started as $RUN_UID:$RUN_GID, so PUID=$PUID and PGID=$PGID are not used." >&2
    fi
    # Nothing here can fix ownership, so fail now with the fix in the
    # message rather than with a database error later.
    probe="$DATA_DIR/.ryokan-write-test.$$"
    if ! ( : > "$probe" ) 2>/dev/null; then
        echo "Error: $DATA_DIR is not writable by $RUN_UID:$RUN_GID, the user this container was started as. Give that user the folder or volume mounted there (for a folder on the host: chown -R $RUN_UID:$RUN_GID on it). Or start the container without a user set, and PUID and PGID take care of it." >&2
        exit 1
    fi
    rm -f "$probe"
    # The folder can be writable while its files are not (a chown
    # without -R). Only the default paths are checked: a file a variable
    # moved or replaces is not this folder's.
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
# A `ryokan` name for `whoami` in a custom script, `docker exec -u ryokan`
# and `ls -l`, where /etc is writable. Nothing depends on it.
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
# Only files not already owned by PUID, so a warm start changes nothing.
# /downloads and /media/* are deliberately never chowned: they belong to
# the host, and a big library would stall startup for hours.
# `-h` re-owns a symlink itself, never its target: a link planted in the
# data dir (a restored archive, a shared volume) must not get, say,
# /etc/passwd chowned by this root process.
find "$DATA_DIR" \! -user "$PUID" -exec chown -h "$PUID:$PGID" {} + 2>/dev/null || true
private_data_dir

if [ -n "$UMASK_VALUE" ]; then
    umask "$UMASK_VALUE"
fi
# gosu resets HOME (to / for an id with no passwd entry), so set it again.
exec gosu "$PUID:$PGID" env HOME="$DATA_DIR" "$@"
