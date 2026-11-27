#!/usr/bin/env bash
# Dank PDF (Rust) installer
#   ./install.sh                 build + install for the current user (~/.local)
#   ./install.sh --system        install system-wide (/usr/local, needs sudo)
#   ./install.sh --no-deps       skip system dependency installation
#   ./install.sh --set-default   also make Dank PDF the default PDF viewer
# Requires: rust toolchain (cargo), GTK4 >= 4.10 dev files, poppler-glib dev files.
set -euo pipefail

APP_ID="io.dankpdf.Viewer"
BIN_NAME="dank-pdf"
SRC_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

SYSTEM=0 DEPS=1 SET_DEFAULT=0
for arg in "$@"; do
  case "$arg" in
    --system)      SYSTEM=1 ;;
    --no-deps)     DEPS=0 ;;
    --set-default) SET_DEFAULT=1 ;;
    -h|--help)     sed -n '2,7p' "${BASH_SOURCE[0]}"; exit 0 ;;
    *) echo "Unknown option: $arg" >&2; exit 1 ;;
  esac
done

info() { echo $'\e[32m==>\e[0m' "$*"; }
die()  { echo $'\e[31mxx\e[0m' "$*" >&2; exit 1; }

if [[ $SYSTEM -eq 1 ]]; then
  PREFIX="/usr/local"; SUDO=""; [[ $EUID -ne 0 ]] && SUDO="sudo"
  BIN_DIR="$PREFIX/bin"; APP_DIR="$PREFIX/share/applications"
  ICON_DIR="$PREFIX/share/icons/hicolor/scalable/apps"
else
  SUDO=""; DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
  BIN_DIR="$HOME/.local/bin"; APP_DIR="$DATA_HOME/applications"
  ICON_DIR="$DATA_HOME/icons/hicolor/scalable/apps"
fi

if [[ $DEPS -eq 1 ]]; then
  s="sudo"; [[ $EUID -eq 0 ]] && s=""
  if   command -v pacman  >/dev/null; then $s pacman -S --needed --noconfirm rust gtk4 poppler-glib pkgconf
  elif command -v apt-get >/dev/null; then $s apt-get install -y cargo libgtk-4-dev libpoppler-glib-dev pkg-config
  elif command -v dnf     >/dev/null; then $s dnf install -y cargo gtk4-devel poppler-glib-devel pkgconf
  elif command -v zypper  >/dev/null; then $s zypper --non-interactive install cargo gtk4-devel poppler-glib-devel pkg-config
  else echo "Unknown package manager: install cargo, GTK4 and poppler-glib dev packages manually." >&2; fi
fi

command -v cargo >/dev/null || die "cargo not found"
# cargo expects src/main.rs; accept a main.rs sitting next to Cargo.toml too
if [[ ! -f "$SRC_DIR/src/main.rs" ]]; then
  [[ -f "$SRC_DIR/main.rs" ]] || die "main.rs not found (expected src/main.rs next to Cargo.toml)"
  info "Moving main.rs into src/"
  mkdir -p "$SRC_DIR/src" && mv "$SRC_DIR/main.rs" "$SRC_DIR/src/main.rs"
fi
info "Building (release)"
( cd "$SRC_DIR" && cargo build --release )

info "Installing $BIN_NAME to $BIN_DIR"
$SUDO install -Dm755 "$SRC_DIR/target/release/$BIN_NAME" "$BIN_DIR/$BIN_NAME"

tmp="$(mktemp)"
cat >"$tmp" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" width="128" height="128" viewBox="0 0 128 128">
  <rect x="20" y="8" width="88" height="112" rx="12" fill="#d0bcff"/>
  <rect x="8" y="8" width="26" height="112" rx="10" fill="#381e72"/>
  <rect x="48" y="30" width="48" height="7" rx="3.5" fill="#381e72" opacity=".8"/>
  <rect x="48" y="48" width="48" height="7" rx="3.5" fill="#381e72" opacity=".6"/>
  <rect x="48" y="66" width="34" height="7" rx="3.5" fill="#381e72" opacity=".6"/>
</svg>
EOF
$SUDO install -Dm644 "$tmp" "$ICON_DIR/$APP_ID.svg"; rm -f "$tmp"

tmp="$(mktemp)"
cat >"$tmp" <<EOF
[Desktop Entry]
Type=Application
Name=Dank PDF
GenericName=PDF Viewer
Comment=Lightweight sidebar-only PDF viewer
Exec=$BIN_DIR/$BIN_NAME %F
Icon=$APP_ID
Terminal=false
Categories=Office;Viewer;GTK;
MimeType=application/pdf;
StartupWMClass=$APP_ID
EOF
$SUDO install -Dm644 "$tmp" "$APP_DIR/$APP_ID.desktop"; rm -f "$tmp"

command -v update-desktop-database >/dev/null && $SUDO update-desktop-database "$APP_DIR" 2>/dev/null || true
if [[ $SET_DEFAULT -eq 1 ]] && command -v xdg-mime >/dev/null; then
  xdg-mime default "$APP_ID.desktop" application/pdf && info "Set as default PDF viewer"
fi
info "Done. Run: $BIN_NAME file.pdf"
[[ $SYSTEM -eq 0 && ":$PATH:" != *":$BIN_DIR:"* ]] && echo "!! $BIN_DIR is not in your PATH" >&2
exit 0
