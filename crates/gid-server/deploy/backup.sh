#!/bin/sh
# Daily consistent copies of every project (both SQLite files), kept 14 days.
# cron: 17 3 * * *  /usr/local/bin/gid-backup.sh
set -eu
DATA=${GID_SERVER_DATA:-/var/lib/gid-server}
OUT=${GID_BACKUP_DIR:-/var/backups/gid-server}
DAY=$(date +%Y-%m-%d)
mkdir -p "$OUT/$DAY"
for dir in "$DATA"/*/; do
  [ -f "$dir/server.db" ] || continue
  ns=$(basename "$dir")
  mkdir -p "$OUT/$DAY/$ns"
  # .backup is safe while the server writes (WAL).
  sqlite3 "$dir/server.db" ".backup '$OUT/$DAY/$ns/server.db'"
  sqlite3 "$dir/graph.db"  ".backup '$OUT/$DAY/$ns/graph.db'"
done
find "$OUT" -mindepth 1 -maxdepth 1 -type d -mtime +14 -exec rm -rf {} +
echo "backup $DAY: $(ls "$OUT/$DAY" | wc -l) project(s)"
