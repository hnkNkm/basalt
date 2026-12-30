#!/bin/sh
# P14 host backup/restore for build/os.img.
#
#   scripts/backup.sh [backup]       fsck-verify build/os.img, copy it to
#                                    backups/os-YYYYMMDD-HHMMSS.img, fsck the
#                                    copy, record backups/os-...img.sha256 and
#                                    verify the recorded checksum
#   scripts/backup.sh restore FILE   verify FILE (fsck + recorded sha256),
#                                    restore it to build/os.img and fsck the
#                                    restored image
#   scripts/backup.sh verify FILE    fsck + recorded sha256 check only
#   scripts/backup.sh list           list backups and checksum status
#
# Usage: run inside `nix develop` (or with fsck.fat and sha256sum on PATH).
set -eu
cd "$(dirname "$0")/.."

IMG=${BACKUP_IMAGE:-build/os.img}
DIR=backups

fail() {
    echo "backup: FAIL - $*" >&2
    exit 1
}

usage() {
    echo "usage: scripts/backup.sh [backup] | restore FILE | verify FILE | list" >&2
    exit 2
}

need_tools() {
    command -v fsck.fat > /dev/null 2>&1 || fail "host fsck.fat not available (dosfstools required)"
    command -v sha256sum > /dev/null 2>&1 || fail "host sha256sum not available"
}

fsck_check() {
    f=$1
    [ -f "$f" ] || fail "missing image $f"
    if ! out=$(fsck.fat -n "$f" 2>&1); then
        echo "backup: FAIL - fsck.fat -n reports problems for $f:" >&2
        echo "$out" >&2
        return 1
    fi
}

checksum_file() {
    f=$1
    d=$(dirname "$f")
    b=$(basename "$f")
    if [ ! -f "$d/$b.sha256" ]; then
        echo "backup: FAIL - missing checksum file $d/$b.sha256" >&2
        return 1
    fi
    if ! out=$(cd "$d" && sha256sum -c "$b.sha256" 2>&1); then
        echo "backup: FAIL - sha256 check failed for $f:" >&2
        echo "$out" >&2
        return 1
    fi
}

hash_of() {
    sha256sum "$1" | cut -d' ' -f1
}

do_backup() {
    [ -f "$IMG" ] || fail "$IMG is missing (run scripts/build.sh)"
    fsck_check "$IMG"
    mkdir -p "$DIR"
    ts=$(date +%Y%m%d-%H%M%S)
    dest=$DIR/os-$ts.img
    n=1
    while [ -e "$dest" ] || [ -e "$dest.sha256" ]; do
        n=$((n + 1))
        dest=$DIR/os-$ts-$n.img
    done
    cp "$IMG" "$dest"
    fsck_check "$dest"
    b=$(basename "$dest")
    (cd "$DIR" && sha256sum "$b" > "$b.sha256")
    checksum_file "$dest"
    echo "backup: created $dest ($(hash_of "$dest"))"
}

do_restore() {
    [ $# -eq 1 ] || usage
    src=$1
    [ -f "$src" ] || fail "backup $src is missing"
    fsck_check "$src"
    checksum_file "$src"
    want=$(cut -d' ' -f1 "$(dirname "$src")/$(basename "$src").sha256")
    mkdir -p "$(dirname "$IMG")"
    tmp=$IMG.restore.$$
    cp "$src" "$tmp"
    fsck_check "$tmp"
    got=$(hash_of "$tmp")
    if [ "$want" != "$got" ]; then
        rm -f "$tmp"
        fail "restored copy hash $got does not match recorded $want"
    fi
    mv "$tmp" "$IMG"
    fsck_check "$IMG"
    echo "backup: restored $src -> $IMG ($got)"
}

do_verify() {
    [ $# -eq 1 ] || usage
    src=$1
    fsck_check "$src"
    checksum_file "$src"
    echo "backup: ok $src ($(hash_of "$src"))"
}

do_list() {
    found=0
    for f in "$DIR"/os-*.img; do
        [ -e "$f" ] || continue
        found=1
        if checksum_file "$f" > /dev/null 2>&1; then
            echo "$f (sha256 ok)"
        else
            echo "$f (sha256 missing/bad)"
        fi
    done
    if [ "$found" -eq 0 ]; then
        echo "backup: no backups in $DIR"
    fi
}

need_tools
case ${1:-backup} in
    backup)
        [ $# -le 1 ] || usage
        do_backup
        ;;
    restore)
        shift
        do_restore "$@"
        ;;
    verify)
        shift
        do_verify "$@"
        ;;
    list)
        [ $# -eq 1 ] || usage
        do_list
        ;;
    -h|--help)
        usage
        ;;
    *)
        usage
        ;;
esac
