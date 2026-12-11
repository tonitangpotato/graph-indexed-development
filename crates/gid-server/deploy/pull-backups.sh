#!/bin/sh
# On your own machine: copy the server's backups home (off-site copy).
# usage: pull-backups.sh user@gid.example.com [~/Backups/gid-server]
set -eu
HOST=$1
DEST=${2:-$HOME/Backups/gid-server}
mkdir -p "$DEST"
rsync -az --delete "$HOST:/var/backups/gid-server/" "$DEST/"
echo "pulled to $DEST"
