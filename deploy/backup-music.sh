#!/usr/bin/env bash
# Maintain exactly two music-DB backups: daily and weekly.
# Rust migration: source is SQLite (jmedia-music.db). Use SQLite's online
# backup API so the snapshot is consistent without stopping jmedia.
# Usage: backup-music.sh daily|weekly
set -euo pipefail

MODE="${1:-daily}"
BASE="/home/alvaro/.jmedia"
SRC="$BASE/jmedia-music.db"
LOCK="$BASE/.backup-music.lock"

case "$MODE" in
  daily)  DST="$BASE/jmedia-music-daily.db" ;;
  weekly) DST="$BASE/jmedia-music-weekly.db" ;;
  *) echo "usage: $0 daily|weekly" >&2; exit 2 ;;
esac

exec 9>"$LOCK"
if ! flock -n 9; then
  echo "$(date -Is) skip: another backup is running"
  exit 0
fi

if [ ! -f "$SRC" ]; then
  echo "$(date -Is) ERROR: source missing: $SRC" >&2
  exit 1
fi

TMP="${DST}.tmp"
rm -f "$TMP"
sqlite3 "$SRC" ".backup '$TMP'"
sync
mv -f "$TMP" "$DST"

# Keep only the two canonical SQLite backups; remove any other DB copies.
find "$BASE" -maxdepth 1 -type f -name 'jmedia-music-*.db' \
  ! -name 'jmedia-music-daily.db' \
  ! -name 'jmedia-music-weekly.db' -delete

echo "$(date -Is) $MODE backup ok (online sqlite backup): $DST $(du -h "$DST" | cut -f1)"
