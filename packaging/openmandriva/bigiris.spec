Name:           bigiris
Version:        0.1.0
Release:        1
Summary:        Fast image viewer and batch converter for Linux
# The binary statically links the crates and vendored C libraries listed in
# THIRD_PARTY_LICENSES (mozjpeg, libwebp, libdeflate and mimalloc among them).
License:        GPL-3.0-or-later AND Apache-2.0 AND BSD-2-Clause AND BSD-3-Clause AND IJG AND MIT AND MPL-2.0 AND Unicode-3.0 AND Zlib
URL:            https://github.com/big-comm/bigiris
Source0:        %{url}/archive/refs/tags/v%{version}.tar.gz
# Generated with packaging/openmandriva/make-vendor-tarball.sh. Keeping
# crates vendored makes ABF builds reproducible and independent of crates.io.
Source1:        %{name}-%{version}-vendor.tar.xz

# The vendored crates also carry C sources (mozjpeg, libwebp, libdeflate)
# built with the default C compiler through the `cc` crate; no nasm/cmake.
BuildRequires:  cargo >= 1.95
BuildRequires:  rust >= 1.95
BuildRequires:  gettext
BuildRequires:  desktop-file-utils
BuildRequires:  appstream
BuildRequires:  pkgconfig(gtk4) >= 4.12
BuildRequires:  pkgconfig(libadwaita-1) >= 1.6
BuildRequires:  pkgconfig(dav1d)
# glslc (from shaderc) compiles the AI engines' Vulkan shaders at build
# time; a file dependency keeps the spec independent of the package name.
BuildRequires:  %{_bindir}/glslc
Requires:       bubblewrap
Requires:       util-linux
Requires:       hicolor-icon-theme
# Opened at run time to read HEIC; every other format works without it.
Recommends:     libheif.so.1()(64bit)

%description
BigIris combines a compact, responsive image viewer with Prisma, an optional
workspace for conversions, resize, crop, colour adjustment, animation and
parallel folder processing. It includes native Dolphin ServiceMenus and a CLI.

The AI tools (background removal, AI upscale, denoise, object removal) are
built in but need the image-engine-native weights packages (birefnet-native,
realesrgan-native, scunet-native, lama-native), which OpenMandriva does not
ship yet: until then those tools show as unavailable and upscaling uses
Lanczos3.

%prep
%autosetup -p1 -a1

%build
export CARGO_HOME="%{_builddir}/cargo-home"
export CARGO_TARGET_DIR="%{_builddir}/target"
export CARGO_NET_OFFLINE=true
export RUSTFLAGS="-C debuginfo=2"
cargo build --locked --offline --release --features "gui ai" --package bigiris

while read -r lang; do
    [ -z "$lang" ] && continue
    case "$lang" in \#*) continue ;; esac
    msgfmt --check -o "data/po/${lang}.mo" "data/po/${lang}.po"
done < data/po/LINGUAS

%check
export CARGO_HOME="%{_builddir}/cargo-home"
export CARGO_TARGET_DIR="%{_builddir}/target"
export CARGO_NET_OFFLINE=true
# Must match %%build: different RUSTFLAGS invalidate every cached crate
# and rebuild the whole workspace from scratch.
export RUSTFLAGS="-C debuginfo=2"
# Same gate as the Arch PKGBUILD: codec self-test, then the full test suite.
# Inside a build container that forbids nested namespaces, only the three
# sandbox-dependent CLI tests are filtered (native CI still runs them).
bash scripts/package-check.sh "%{_builddir}/target"
desktop-file-validate data/com.biglinux.Iris.desktop
appstreamcli validate --no-net data/com.biglinux.Iris.metainfo.xml
glib-compile-schemas --strict --dry-run data

%install
install -Dm755 "%{_builddir}/target/release/bigiris" \
    "%{buildroot}%{_bindir}/bigiris"
install -Dm644 data/com.biglinux.Iris.desktop \
    "%{buildroot}%{_datadir}/applications/com.biglinux.Iris.desktop"
install -Dm644 data/com.biglinux.Iris.metainfo.xml \
    "%{buildroot}%{_datadir}/metainfo/com.biglinux.Iris.metainfo.xml"
install -Dm644 data/com.biglinux.Iris.gschema.xml \
    "%{buildroot}%{_datadir}/glib-2.0/schemas/com.biglinux.Iris.gschema.xml"
install -Dm644 data/icons/hicolor/scalable/apps/com.biglinux.Iris.svg \
    "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/com.biglinux.Iris.svg"
while read -r lang; do
    [ -z "$lang" ] && continue
    case "$lang" in \#*) continue ;; esac
    install -Dm644 "data/po/${lang}.mo" \
        "%{buildroot}%{_datadir}/locale/${lang}/LC_MESSAGES/bigiris.mo"
done < data/po/LINGUAS

"%{_builddir}/target/release/bigiris" install-integrations --system \
    --destdir="%{buildroot}"

%post
# Thunar keeps custom actions in /etc/xdg/Thunar/uca.xml, which belongs to
# the thunar package, so BigIris cannot ship them system-wide. Each user
# merges them into ~/.config/Thunar/uca.xml instead.
if command -v thunar >/dev/null 2>&1; then
    echo 'Thunar: run "bigiris install-integrations --user" as your user to add'
    echo 'the BigIris actions to the Thunar context menu. It only writes'
    echo '~/.config/Thunar/uca.xml; the other file managers use the copies this'
    echo 'package installs in /usr/share.'
fi

%files
%license LICENSE NOTICE THIRD_PARTY_LICENSES
%doc README.md
%{_bindir}/bigiris
%{_datadir}/applications/com.biglinux.Iris.desktop
%{_datadir}/metainfo/com.biglinux.Iris.metainfo.xml
%{_datadir}/glib-2.0/schemas/com.biglinux.Iris.gschema.xml
%{_datadir}/icons/hicolor/scalable/apps/com.biglinux.Iris.svg
%{_datadir}/locale/*/LC_MESSAGES/bigiris.mo
# The file managers are optional, so their action directories are owned
# here too; RPM lets several packages own one directory.
%dir %{_datadir}/kio
%dir %{_datadir}/kio/servicemenus
%{_datadir}/kio/servicemenus/bigiris-*.desktop
%dir %{_datadir}/nemo
%dir %{_datadir}/nemo/actions
%{_datadir}/nemo/actions/bigiris-*.nemo_action
%dir %{_datadir}/file-manager
%dir %{_datadir}/file-manager/actions
%{_datadir}/file-manager/actions/bigiris-*.desktop
%dir %{_datadir}/contractor
%{_datadir}/contractor/bigiris-*.contract
%dir %{_datadir}/nautilus-python
%dir %{_datadir}/nautilus-python/extensions
%{_datadir}/nautilus-python/extensions/bigiris-menu.py

%changelog
* Sat Sep 12 2026 Leonardo Athayde <leoathayde@gmail.com> 0.1.0-1
- Initial OpenMandriva package
