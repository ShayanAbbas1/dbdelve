#!/usr/bin/env bash
#
# Builds DBDelve for Linux and wraps it in the release tarball: the binary, its
# icons, a desktop entry and an install.sh that puts them where a desktop looks.
#
# Nothing is signed and nothing is installed from here -- the tarball is what
# ships, and unpacking it is the user's half of the job.
#
# DBDELVE_CHANNEL=nightly packages DBDelve Nightly (see dev/linux-channel.sh).
#
# Usage: dev/package-linux.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# shellcheck source=dev/linux-channel.sh
source dev/linux-channel.sh
# Honoured rather than assumed: a build that set CARGO_TARGET_DIR puts the
# binary somewhere else entirely, and reading `target/` regardless is how a
# stale one from an earlier build ends up in the tarball.
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
ARCH="$(uname -m)"
NAME="$SLUG-$VERSION-linux-$ARCH"
STAGE="$TARGET_DIR/linux/$NAME"
TARBALL="$TARGET_DIR/linux/$NAME.tar.gz"

cargo build --release --no-default-features --features "desktop${DBDELVE_FEATURES:+,$DBDELVE_FEATURES}"
# The ODBC bridge links the system's libodbc.so.2, which is never bundled: a
# user needs the unixodbc package to connect through it, and the app itself
# does not link ODBC.
dev/plugins.sh --release
dev/check-linux-floor.sh "$TARGET_DIR/release/dbdelve" "$TARGET_DIR"/release/plugins/odbc/bin/*

rm -rf "$STAGE"
mkdir -p "$STAGE/icons"
install -m 755 "$TARGET_DIR/release/dbdelve" "$STAGE/$SLUG"
# Beside the binary, where db::plugin::discover() looks. Only odbc: the staging
# directory also holds echo after a `dev/plugins.sh --echo`, which is test code.
mkdir -p "$STAGE/plugins"
cp -R "$TARGET_DIR/release/plugins/odbc" "$STAGE/plugins/odbc"
install -m 755 assets/linux/install.sh "$STAGE/install.sh"
install -m 644 assets/linux/dbdelve.xml "$STAGE/$SLUG.xml"
desktop_entry > "$STAGE/$SLUG.desktop"
chmod 644 "$STAGE/$SLUG.desktop"
for SIZE in "${ICON_SIZES[@]}"; do
  install -m 644 "assets/linux/icons/$SLUG-$SIZE.png" "$STAGE/icons/"
done
cp LICENSE NOTICES.md "$STAGE/"
# NOTICES.md points at licenses/OFL-1.1.txt, and the OFL asks that the licence
# travel with the fonts -- which are compiled into the binary above.
cp -R licenses "$STAGE/"

# -C so the archive holds one top-level directory named after the release and
# nothing of the build tree's path.
tar -czf "$TARBALL" -C "$TARGET_DIR/linux" "$NAME"

if command -v sha256sum >/dev/null; then
  SHA="$(sha256sum "$TARBALL" | cut -d' ' -f1)"
else
  SHA="$(shasum -a 256 "$TARBALL" | cut -d' ' -f1)"
fi

echo "built $TARBALL (v$VERSION)"
echo "sha256 $SHA"
