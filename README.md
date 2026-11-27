# Dank PDF (lightweight build)

GTK4 + Poppler sidebar PDF viewer. Tile-rendered, byte-bounded cache.

    ./install.sh                 # build + install for current user (~/.local)
    ./install.sh --system        # system-wide (/usr/local, sudo)
    ./install.sh --no-deps       # skip installing system packages
    ./install.sh --set-default   # make it the default PDF viewer

    ./uninstall.sh               # remove user install
    ./uninstall.sh --system      # remove system install
    ./uninstall.sh --purge       # also delete saved settings

Memory knobs (top of src/main.rs): CACHE_BYTES, TRIM_SLACK, TILE, WHOLE_MAX_BYTES.

## Install from a GitHub release

Grab `dank-pdf_<ver>-1_amd64.deb`, `dank-pdf-<ver>-1.fc*.x86_64.rpm` or `dank-pdf-<ver>-1-x86_64.pkg.tar.zst`
from the [releases](https://github.com/Jagan-Srinivasan/dank-pdf/releases) page (tag `v<version>`):

    # Arch / CachyOS / EndeavourOS
    sudo pacman -U dank-pdf-<ver>-1-x86_64.pkg.tar.zst

    # Debian / Ubuntu / Mint (Ubuntu 24.04+, Debian 13+ or newer due to GTK4 >= 4.10)
    sudo apt install ./dank-pdf_<ver>-1_amd64.deb

    # Fedora / RHEL / openSUSE (via rpm)
    sudo dnf install ./dank-pdf-<ver>-1.fc*.x86_64.rpm

Releases are built and published automatically by GitHub Actions on every `v*` tag
(`.github/workflows/release.yml`).

## Build from source
