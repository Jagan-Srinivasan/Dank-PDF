#!/usr/bin/env bash
# Dank PDF uninstaller
#   ./uninstall.sh              remove the per-user install (~/.local)
#   ./uninstall.sh --system     remove the system-wide install (/usr/local, needs sudo)
#   ./uninstall.sh --purge      also delete saved settings/last-read pages (~/.config/dank-pdf)
set -euo pipefail

APP_ID="io.dankpdf.Viewer"
BIN_NAME="dank-pdf"

SYSTEM=0 PURGE=0
for arg in "$@"; do
  case "$arg" in
    --system) SYSTEM=1 ;;
    --purge)  PURGE=1 ;;
    -h|--help) sed -n '2,5p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done

info() { echo $'\e[32m==>\e[0m' "$*"; }

if [[ $SYSTEM -eq 1 ]]; then
  PREFIX="/usr/local"; SUDO=""; [[ $EUID -ne 0 ]] && SUDO="sudo"
  BIN_DIR="$PREFIX/bin"; APP_DIR="$PREFIX/share/applications"
  ICON_DIR="$PREFIX/share/icons/hicolor/scalable/apps"
else
  SUDO=""; DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
  BIN_DIR="$HOME/.local/bin"; APP_DIR="$DATA_HOME/applications"
  ICON_DIR="$DATA_HOME/icons/hicolor/scalable/apps"
fi

for f in "$BIN_DIR/$BIN_NAME" "$APP_DIR/$APP_ID.desktop" "$ICON_DIR/$APP_ID.svg"; do
  if [[ -e "$f" ]]; then
    info "Removing $f"
    $SUDO rm -f "$f"
  fi
done

command -v update-desktop-database >/dev/null && $SUDO update-desktop-database "$APP_DIR" 2>/dev/null || true

# If Dank PDF was the default PDF viewer, drop that association.
MIMEAPPS="${XDG_CONFIG_HOME:-$HOME/.config}/mimeapps.list"
if [[ -f "$MIMEAPPS" ]] && grep -q "$APP_ID.desktop" "$MIMEAPPS"; then
  info "Removing default-viewer association from $MIMEAPPS"
  sed -i "/$APP_ID\.desktop/d" "$MIMEAPPS"
fi

if [[ $PURGE -eq 1 ]]; then
  CFG="${XDG_CONFIG_HOME:-$HOME/.config}/dank-pdf"
  [[ -d "$CFG" ]] && { info "Removing settings $CFG"; rm -rf "$CFG"; }
fi

info "Dank PDF uninstalled."
exit 0
