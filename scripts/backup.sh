#!/bin/sh
# backup.sh: dump the compose stack's database (pg_dump -Fc) to a local directory or to
# another host over ssh, and keep the newest dumps and a few weekly ones there.
#
#   scripts/backup.sh                  dump to $MAGNETAR_BACKUP_DEST
#
# Settings (environment):
#   MAGNETAR_BACKUP_DEST           a local directory, or host:directory (ssh). Required.
#   MAGNETAR_BACKUP_KEEP           newest dumps to keep (default 7)
#   MAGNETAR_BACKUP_KEEP_WEEKLY    besides those, the last dump of each of this many earlier
#                                  weeks (default 4, 0 = none)
#   MAGNETAR_BACKUP_ALLOW_SMALLER  1 = accept a dump much smaller than the previous one, once
#   DOCKER                         docker command (default docker; e.g. "sudo -n docker")
#   COMPOSE_DIR                    checkout holding compose.yml (default: this script's parent)
#
# The dump is consistent while the server runs (one snapshot). It is written to a .part file
# and renamed only when pg_dump succeeded, so a failed run never replaces a good dump.
# A dump under 70 % of the previous one may mean lost data: it is put aside as *.dump.small,
# nothing is deleted, and the exit code is 1, every night until it is accepted (see above).
# Dumps of the 2026 database are called magnetar-<date>.dump, those of its successor
# magnetar2-<date>.dump. Each kind is compared with, and rotated among, its own kind only.
# Restore: docs/DOCKER.md "Backups".
set -eu

die() { printf 'backup: %s\n' "$*" >&2; exit 1; }

DEST=${MAGNETAR_BACKUP_DEST:?MAGNETAR_BACKUP_DEST is not set (a directory or host:directory)}
KEEP=${MAGNETAR_BACKUP_KEEP:-7}
WEEKLY=${MAGNETAR_BACKUP_KEEP_WEEKLY:-4}
DOCKER=${DOCKER:-docker}
COMPOSE_DIR=${COMPOSE_DIR:-$(cd "$(dirname "$0")/.." && pwd)}
case $KEEP in '' | *[!0-9]*) die "MAGNETAR_BACKUP_KEEP must be a number" ;; esac
[ "$KEEP" -ge 1 ] || die "MAGNETAR_BACKUP_KEEP must be at least 1"
case $WEEKLY in '' | *[!0-9]*) die "MAGNETAR_BACKUP_KEEP_WEEKLY must be a number" ;; esac
# First migration of the present schema (crates/server/src/db/guard.rs, BASELINE).
BASELINE=20270101000000
MIN_PERCENT=70

cd "$COMPOSE_DIR"

# Run a command in the db container.
in_db() {
  # shellcheck disable=SC2086 # DOCKER may be "sudo -n docker"
  $DOCKER compose exec -T db sh -c "$1"
}

# Run a command in the destination directory.
at_dest() {
  case $DEST in
    *:*)
      # Through sh: the login shell there may be another kind.
      quoted=$(printf '%s' "cd '${DEST#*:}' && { $1; }" | sed "s/'/'\\\\''/g")
      ssh -o BatchMode=yes "${DEST%%:*}" "sh -c '$quoted'"
      ;;
    *) (cd "$DEST" && sh -c "$1") ;;
  esac
}

# Of the dumps named on stdin, newest first: those to delete.
stale() {
  n=0 weekly=0 weeks=' '
  while read -r f; do
    day=${f#"$series"-}
    # A name without a date is not one of ours to judge.
    week=$(date -d "${day%%T*}" +%G-%V) || continue
    n=$((n + 1))
    if [ "$n" -gt "$KEEP" ]; then
      case $weeks in *" $week "*) printf '%s\n' "$f"; continue ;; esac
      if [ "$weekly" -ge "$WEEKLY" ]; then printf '%s\n' "$f"; continue; fi
      weekly=$((weekly + 1))
    fi
    weeks="$weeks$week "
  done
}

# Which database this is: the container runs the old one until the change over.
# shellcheck disable=SC2016 # expanded in the container
version=$(in_db 'psql -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Atqc "SELECT coalesce(min(version), 0) FROM _sqlx_migrations"' </dev/null) ||
  die "cannot read the schema version: no Magnetar database in the db service? Nothing was done"
case $version in '' | 0 | *[!0-9]*) die "the database holds no Magnetar schema; nothing was done" ;; esac
if [ "$version" -ge "$BASELINE" ]; then series=magnetar2; else series=magnetar; fi

name=$series-$(date +%Y-%m-%dT%H%M).dump
d='[0-9][0-9]'
ours="$series-$d$d-$d-${d}T$d$d.dump"

case $DEST in
  *:*) ssh -n -o BatchMode=yes "${DEST%%:*}" "mkdir -p '${DEST#*:}'" || die "cannot reach ${DEST%%:*}" ;;
  *) mkdir -p "$DEST" ;;
esac
# "size name" of the dumps there, newest first.
listing=$(at_dest "LC_ALL=C ls -ln $ours 2>/dev/null || :" </dev/null) || die "cannot list the dumps in $DEST"
before=$(printf '%s\n' "$listing" | awk 'NF { print $5, $NF }' | sort -r -k 2)

# pipefail is not POSIX: check pg_dump's status through a marker file.
status=$(mktemp)
trap 'rm -f "$status"' EXIT
# shellcheck disable=SC2016 # expanded in the container
if ! { in_db 'pg_dump -U "$POSTGRES_USER" -Fc "$POSTGRES_DB"' </dev/null || echo fail >"$status"; } |
  at_dest "cat > '$name.part'" || [ -s "$status" ]; then
  at_dest "rm -f '$name.part'" </dev/null || :
  die "pg_dump or writing the dump failed; previous dumps kept"
fi

size=$(at_dest "wc -c < '$name.part'" </dev/null | tr -d ' ')
previous=${before%% *}
if [ -n "$previous" ] && [ "${MAGNETAR_BACKUP_ALLOW_SMALLER:-0}" != 1 ] &&
  [ $((size * 100)) -lt $((previous * MIN_PERCENT)) ]; then
  at_dest "rm -f $series-*.dump.small && mv '$name.part' '$name.small'" </dev/null
  die "the dump has $size bytes, the previous one $previous (under $MIN_PERCENT %): kept as" \
    "$name.small, nothing deleted. If the database did shrink, run this once with" \
    "MAGNETAR_BACKUP_ALLOW_SMALLER=1"
fi
at_dest "mv '$name.part' '$name' && rm -f $series-*.dump.small" </dev/null

doomed=$({ printf '%s\n' "$name"; printf '%s\n' "$before" | awk -v new="$name" 'NF && $2 != new { print $2 }'; } |
  stale | tr '\n' ' ')
[ -z "$doomed" ] || at_dest "rm -f -- $doomed" </dev/null
printf 'backup: %s (%s MiB) at %s, keeping %s and the last of %s earlier weeks\n' \
  "$name" "$((size / 1048576))" "$DEST" "$KEEP" "$WEEKLY"
