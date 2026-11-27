Name:           dank-pdf
Version:        0.2.0
Release:        1%{?dist}
Summary:        Lightweight sidebar-only PDF viewer with page tools (GTK4 + Poppler)
License:        MIT
URL:            https://github.com/Jagan-Srinivasan/dank-pdf
Source0:        %{name}-%{version}.tar.gz
# No debuginfo/debugsource subpackages in releases
%define debug_package %{nil}
BuildRequires:  rust
BuildRequires:  cargo
BuildRequires:  gtk4-devel
BuildRequires:  poppler-glib-devel
BuildRequires:  gcc
Requires:       gtk4
Requires:       poppler-glib
BuildArch:      x86_64

%description
Tiny, top-bar-less PDF viewer for Hyprland / DankMaterialShell: tile-rendered
pages, sidebar tools, thumbnails and page extraction (GTK4 + Poppler).

%prep
%setup -q

%build
cargo build --release --locked

%install
install -Dm755 target/release/dank-pdf %{buildroot}%{_bindir}/dank-pdf
install -Dm644 assets/io.dankpdf.Viewer.desktop %{buildroot}%{_datadir}/applications/io.dankpdf.Viewer.desktop
install -Dm644 assets/io.dankpdf.Viewer.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/io.dankpdf.Viewer.svg

%files
%license LICENSE
%{_bindir}/dank-pdf
%{_datadir}/applications/io.dankpdf.Viewer.desktop
%{_datadir}/icons/hicolor/scalable/apps/io.dankpdf.Viewer.svg

%changelog
* Fri Nov 27 2026 Jagan Srinivasan <jaganrmkcet@gmail.com> - 0.2.0-1
- Release packages without debug subpackages

* Fri Nov 27 2026 Jagan Srinivasan <jaganrmkcet@gmail.com> - 0.1.0-1
- Initial package
