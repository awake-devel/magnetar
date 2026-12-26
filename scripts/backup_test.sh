#!/bin/sh
# Tests of scripts/backup.sh with stub docker, ssh and date commands in a scratch directory.
# Nothing real is dumped, contacted or deleted.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-${XDG_CACHE_HOME:-$HOME/.cache}}/magnetar-backup-test.XXXXXX")
trap 'rm -rf "$work"' EXIT
real_date=$(command -v date)
mkdir "$work/bin" "$work/tmp"

# STUB_VERSION: first migration of the database (empty: it cannot be read). STUB_SIZE: bytes of
# the dump. STUB_FAIL=1: pg_dump writes them and fails.
cat >"$work/bin/docker" <<'STUB'
#!/bin/sh
case "$*" in
  *psql*) [ -n "$STUB_VERSION" ] && echo "$STUB_VERSION" ;;
  *pg_dump*) head -c "$STUB_SIZE" /dev/zero; [ "${STUB_FAIL:-0}" = 0 ] ;;
  *) echo "unexpected: docker $*" >&2; exit 9 ;;
esac
STUB
# Runs the command here; the host "down" does not answer, "half" fails to list files.
cat >"$work/bin/ssh" <<'STUB'
#!/bin/sh
while :; do case $1 in -o) shift 2 ;; -*) shift ;; *) break ;; esac; done
[ "$1" != down ] || exit 255
case "$1 $2" in half*ls\ -ln*) exit 255 ;; esac
exec sh -c "$2"
STUB
cat >"$work/bin/date" <<STUB
#!/bin/sh
[ "\$1" = -d ] || { echo "\$STUB_NOW"; exit; }
exec $real_date "\$@"
STUB
chmod +x "$work/bin/"*

OLD=20261025000000
NEW=20270101000000
failed=0
fail() { echo "FAILED: $1" >&2; failed=1; }

# run <day> <bytes> [VAR=value...]: one backup to $dest; its output in $work/out.
run() {
  now=${1}T0430 size=$2
  shift 2
  env PATH="$work/bin:$PATH" TMPDIR="$work/tmp" COMPOSE_DIR="$work" DOCKER=docker \
    MAGNETAR_BACKUP_DEST="$dest" STUB_VERSION=$NEW STUB_NOW="$now" STUB_SIZE="$size" "$@" \
    sh "$here/backup.sh" >"$work/out" 2>&1
}
has() { [ -f "$dir/$1" ] || fail "$where: $1 is missing"; }
gone() { [ ! -e "$dir/$1" ] || fail "$where: $1 is still there"; }
count() { find "$dir" -name "$1" | wc -l | tr -d ' '; }
is() { [ "$2" = "$3" ] || fail "$where: $1 is $2, not $3"; }

for where in local ssh; do
  dir=$work/$where
  if [ $where = local ]; then dest=$dir; else dest=host:$dir; fi

  # The old database, then the first dump of the new one, far smaller: it is not compared with
  # the old dumps and does not push one of them out.
  for d in 01 02 03; do run 2026-12-$d 9000 STUB_VERSION=$OLD MAGNETAR_BACKUP_KEEP=3 || fail "$where: old $d"; done
  is "old dumps" "$(count 'magnetar-*.dump')" 3
  run 2027-01-01 100 MAGNETAR_BACKUP_KEEP=1 MAGNETAR_BACKUP_KEEP_WEEKLY=0 || fail "$where: first new dump"
  has magnetar2-2027-01-01T0430.dump
  is "old dumps after it" "$(count 'magnetar-*.dump')" 3

  # Under 70 %: put aside, nothing deleted, exit 1; again the next night (it is compared with
  # the last good dump, not with the one put aside).
  run 2027-01-02 1000 || fail "$where: a larger dump"
  for d in 03 04; do
    if run 2027-01-$d 699 MAGNETAR_BACKUP_KEEP=1 MAGNETAR_BACKUP_KEEP_WEEKLY=0; then fail "$where: small dump accepted on $d"; fi
    grep -q MAGNETAR_BACKUP_ALLOW_SMALLER=1 "$work/out" || fail "$where: no way out named"
    has magnetar2-2027-01-$d"T0430.dump.small"
    gone magnetar2-2027-01-$d"T0430.dump"
  done
  is "dumps put aside" "$(count '*.small')" 1
  is "good dumps" "$(count 'magnetar2-*.dump')" 2
  run 2027-01-05 699 MAGNETAR_BACKUP_ALLOW_SMALLER=1 || fail "$where: override"
  is "dumps put aside after it" "$(count '*.small')" 0
  run 2027-01-06 490 || fail "$where: 70 % is enough"

  # pg_dump fails after writing something, the database cannot be read, or is no Magnetar's.
  before=$(ls -l "$dir")
  if run 2027-01-07 5000 STUB_FAIL=1 MAGNETAR_BACKUP_KEEP=1; then fail "$where: failed pg_dump accepted"; fi
  if run 2027-01-07 5000 STUB_VERSION= MAGNETAR_BACKUP_KEEP=1; then fail "$where: unreadable database accepted"; fi
  if run 2027-01-07 5000 STUB_VERSION=0 MAGNETAR_BACKUP_KEEP=1; then fail "$where: empty database accepted"; fi
  is "directory after failures" "$(ls -l "$dir")" "$before"

  # Ten weeks of nights: the last 7, and the last (Sunday) of each of the 4 weeks before. A file
  # that is not one of the script's stays.
  : >"$dir/magnetar2-mine.dump"
  i=0
  while [ $i -lt 70 ]; do
    run "$("$real_date" -d "2027-02-01 + $i days" +%F)" 1000 || fail "$where: night $i"
    i=$((i + 1))
  done
  # 2027-04-11 is a Sunday: 04-05 to 04-11 are the last 7.
  want='04-11 04-10 04-09 04-08 04-07 04-06 04-05 04-04 03-28 03-21 03-14'
  for d in $want; do has "magnetar2-2027-${d}T0430.dump"; done
  is "dumps kept" "$(count 'magnetar2-2027-*.dump')" 11
  has magnetar2-mine.dump
  is "old dumps at the end" "$(count 'magnetar-*.dump')" 3
  is "unfinished files" "$(count '*.part')" 0
done

dest=down:/x
if run 2027-01-01 100; then fail "unreachable host accepted"; fi
# Not taken for an empty directory, where any dump would do.
dir=$work/half dest=half:$work/half where=half
if run 2027-01-01 100; then fail "failed listing accepted"; fi
is "files written" "$(count '*')" 1
is "temporary files left" "$(find "$work/tmp" -type f | wc -l | tr -d ' ')" 0

[ $failed = 0 ] || exit 1
echo "backup.sh: ok"
