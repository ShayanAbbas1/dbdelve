#!/usr/bin/env bash
#
# Installs DBDelve for the current user, out of the unpacked release tarball.
# The same script ships in DBDelve Nightly's tarball, whose binary is
# dbdelve-nightly: every name below follows the binary beside it, so the two
# install side by side.
#
# Everything lands under ~/.local, so this never needs root and never fights
# the distribution's package manager over a path it owns.
#
# Usage: ./install.sh [--uninstall]
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SLUG=dbdelve
if [[ -f "$HERE/dbdelve-nightly" ]]; then
  SLUG=dbdelve-nightly
fi
BIN="$HOME/.local/bin"
SHARE="${XDG_DATA_HOME:-$HOME/.local/share}"
ICONS="$SHARE/icons/hicolor"
APPS="$SHARE/applications"
MIME="$SHARE/mime"
# The binary lands alone in ~/.local/bin, so its bridge goes to the per-user
# plugin directory db::plugin::discover() also reads, not beside the binary.
DATA="$SHARE/$SLUG"
PLUGINS="$DATA/plugins"
# The bridge's staged and backup copies: beside plugins/ rather than in it,
# where another DBDelve would load them, and on its filesystem, so moving one
# into place is a rename.
STAGED="$DATA/.odbc.new"
BACKUP="$DATA/.odbc.old"
SIZES=(16 32 64 128 256 512)

# One install or uninstall at a time: two would share the staged and backup
# names above and undo each other's work. A lock file of this script's own --
# the app's updater, which runs this, already holds one on ~/.local/bin.
mkdir -p "$DATA"
if command -v flock >/dev/null; then
  exec 9>"$DATA/.install.lock"
  flock -n 9 || {
    echo "another $SLUG install is running" >&2
    exit 1
  }
fi

refresh() {
  # A headless installation may have none of the desktop utilities.
  if command -v update-mime-database >/dev/null; then
    update-mime-database "$MIME" || true
  fi
  if command -v update-desktop-database >/dev/null; then
    update-desktop-database "$APPS" || true
  fi
  if command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -qtf "$ICONS" || true
  fi
}

if [[ "${1:-}" == --uninstall ]]; then
  rm -f "$BIN/$SLUG" "$BIN/.$SLUG.new" "$APPS/$SLUG.desktop"
  rm -f "$MIME/packages/$SLUG.xml"
  rm -rf "$PLUGINS/odbc" "$STAGED" "$BACKUP"
  for size in "${SIZES[@]}"; do
    rm -f "$ICONS/${size}x${size}/apps/$SLUG.png"
  done
  refresh
  # Connections, query history and saved passwords are deliberately left: an
  # uninstall here is usually a reinstall, and they live outside all of this.
  echo "removed $SLUG -- data in ~/.local/share/$SLUG was left alone"
  exit 0
fi

mkdir -p "$BIN" "$APPS" "$PLUGINS" "$MIME/packages"

# A run killed during its commit, below, left the backup. With the new binary
# still staged, or no bridge in place, the commit had not finished and the
# backup is the installed bridge; otherwise it had, and the backup is spare.
if [[ -d "$BACKUP" ]]; then
  if [[ -e "$BIN/.$SLUG.new" || ! -e "$PLUGINS/odbc" ]]; then
    rm -rf "$PLUGINS/odbc"
    mv "$BACKUP" "$PLUGINS/odbc"
  else
    rm -rf "$BACKUP"
  fi
fi

# The binary and its bridge are copied beside where they go, then renamed into
# place only once both copies are whole, and a failure part way through the
# renames puts the old bridge back. A running DBDelve -- the one updating
# itself, say -- keeps the files it started from.
moved_aside=
swapped=
committed=
roll_back() {
  if [[ -z "$committed" ]]; then
    if [[ -n "$swapped" ]]; then
      rm -rf "$PLUGINS/odbc"
    fi
    if [[ -n "$moved_aside" && ! -e "$PLUGINS/odbc" ]]; then
      mv "$BACKUP" "$PLUGINS/odbc"
    fi
  fi
  rm -rf "$BIN/.$SLUG.new" "$STAGED"
}
trap roll_back EXIT
trap 'exit 1' HUP INT TERM
rm -rf "$BIN/.$SLUG.new" "$STAGED"
install -m 755 "$HERE/$SLUG" "$BIN/.$SLUG.new"
cp -R "$HERE/plugins/odbc" "$STAGED"
# Ignored while only renames run, so a signal cannot land between a rename and
# the flag that records it and leave roll_back undoing the wrong step.
trap '' HUP INT TERM
if [[ -e "$PLUGINS/odbc" || -L "$PLUGINS/odbc" ]]; then
  mv "$PLUGINS/odbc" "$BACKUP"
  moved_aside=1
fi
mv "$STAGED" "$PLUGINS/odbc"
swapped=1
mv -f "$BIN/.$SLUG.new" "$BIN/$SLUG"
committed=1
rm -rf "$BACKUP"
trap 'exit 1' HUP INT TERM
# Exec gets the absolute path rather than the bare name the entry ships with:
# a desktop launches its entries with the session's PATH, and ~/.local/bin only
# joins that at login -- and only when it already existed. Bare `dbdelve` would
# leave the icon there and do nothing when clicked, until the next login.
# A desktop entry unescapes backslashes before parsing the quoted command.
# Double literal percent signs so a path cannot introduce field codes.
# GIO checks the executable before expanding %% escapes, so let env
# receive the absolute path as an argument after expansion.
exe=$(printf '%s' "$BIN/$SLUG" | sed 's/[\\`"$]/\\&/g; s/\\/\\\\/g; s/%/%%/g')
while IFS= read -r line; do
  case "$line" in
    "Exec=$SLUG "*) printf 'Exec=env "%s" %s\n' "$exe" "${line#* }" ;;
    *) printf '%s\n' "$line" ;;
  esac
done < "$HERE/$SLUG.desktop" > "$APPS/$SLUG.desktop"
chmod 644 "$APPS/$SLUG.desktop"
install -m 644 "$HERE/$SLUG.xml" "$MIME/packages/$SLUG.xml"
for size in "${SIZES[@]}"; do
  mkdir -p "$ICONS/${size}x${size}/apps"
  install -m 644 "$HERE/icons/$SLUG-$size.png" "$ICONS/${size}x${size}/apps/$SLUG.png"
done
refresh

echo "installed $BIN/$SLUG"
case ":$PATH:" in
  *":$BIN:"*) ;;
  *) echo "note: $BIN is not on your PATH, so running $SLUG from a terminal needs a new login -- the menu entry works now regardless" >&2 ;;
esac
