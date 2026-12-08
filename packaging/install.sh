#!/bin/sh
set -eu
DIR=$(cd "$(dirname "$0")" && pwd)
echo "Installation de MediaDownloader..."
if [ -f "$DIR/mediadownloader.xpi" ]; then
  "$DIR/mediadownloader" install --xpi "$DIR/mediadownloader.xpi"
else
  "$DIR/mediadownloader" install
fi
echo "Ne déplacez pas ce dossier ensuite ; sinon relancez install.sh."
