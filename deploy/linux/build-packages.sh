#!/bin/bash
# Build the Linux packages from a release binary:  deploy/linux/build-packages.sh <binary> <version> <deb-arch> <out-dir>
#   deb-arch: amd64 | arm64     (the rpm arch is derived: x86_64 | aarch64)
# Builds a .deb with dpkg-deb and, when rpmbuild is installed, a .rpm. Both install the same files:
#   /usr/bin/opentag-engine                    the binary
#   /usr/lib/systemd/system/opentagd.service   deploy/opentagd.service with ExecStart pointing at /usr/bin
#   /usr/share/opentag/                        opentag.env.example and example-config/ (the demo project)
#   /usr/share/doc/opentag-engine/             LICENSE, NOTICE
# and create /etc/opentag, /var/lib/opentag and the opentag user in the maintainer scripts. docs/install.md.
set -euo pipefail
umask 022

bin=${1:?binary}; version=${2:?version}; arch=${3:?deb arch}; out=${4:?out dir}
root=$(cd "$(dirname "$0")/../.." && pwd)
here=$root/deploy/linux
case "$arch" in amd64) rpmarch=x86_64 ;; arm64) rpmarch=aarch64 ;; *) echo "unsupported arch $arch" >&2; exit 1 ;; esac
# a SemVer pre-release 1.2.0-rc.1 sorts before 1.2.0 in deb and rpm with "~"
pkgver=${version/-/\~}
mkdir -p "$out"; out=$(cd "$out" && pwd)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT

stage() {   # stage <dir>: the payload shared by both formats
    local d=$1
    install -D -m 0755 "$bin" "$d/usr/bin/opentag-engine"
    install -d "$d/usr/lib/systemd/system"
    sed 's#/usr/local/bin/opentag-engine#/usr/bin/opentag-engine#' "$root/deploy/opentagd.service" > "$d/usr/lib/systemd/system/opentagd.service"
    chmod 0644 "$d/usr/lib/systemd/system/opentagd.service"
    grep -q '^ExecStart=/usr/bin/opentag-engine ' "$d/usr/lib/systemd/system/opentagd.service"
    install -D -m 0644 "$root/deploy/opentag.env.example" "$d/usr/share/opentag/opentag.env.example"
    install -d "$d/usr/share/opentag"
    cp -r "$root/demo/config" "$d/usr/share/opentag/example-config"
    # what a run of the demo in this checkout left there
    rm -f "$d/usr/share/opentag/example-config"/{opentag.db,opentag.db-journal,users.json,users.json.lock,opentag.ui.env,opentag.ui.env.lock}
    find "$d/usr/share/opentag/example-config" -type d -exec chmod 0755 {} + -o -type f -exec chmod 0644 {} +
    install -D -m 0644 "$root/LICENSE" "$d/usr/share/doc/opentag-engine/LICENSE"
    install -D -m 0644 "$root/NOTICE" "$d/usr/share/doc/opentag-engine/NOTICE"
}

# ---- deb ----
deb=$work/deb; stage "$deb"
install -d "$deb/DEBIAN"
size=$(du -sk "$deb" | cut -f1)
cat > "$deb/DEBIAN/control" <<CTL
Package: opentag-engine
Version: $pkgver
Section: net
Priority: optional
Architecture: $arch
Maintainer: opentag maintainers <noreply@users.noreply.github.com>
Installed-Size: $size
Depends: libc6 (>= 2.31)
Recommends: mosquitto
Homepage: https://github.com/openscada-projects/OpenTag
Description: opentag PLC connectivity server
 Polls PLCs (Modbus, Logix, S7, OPC UA and more) and publishes the values to
 MQTT, Sparkplug B and an OPC UA server. Installs the opentagd systemd service;
 you start it when you have set the broker (see
 /usr/share/doc/opentag-engine and the docs).
CTL
install -m 0755 "$here/postinstall.sh"  "$deb/DEBIAN/postinst"
install -m 0755 "$here/preremove.sh"    "$deb/DEBIAN/prerm"
install -m 0755 "$here/postremove.sh"   "$deb/DEBIAN/postrm"
fakeroot dpkg-deb --root-owner-group -Zxz --build "$deb" "$out/opentag-engine-${pkgver}-linux-${arch}.deb" >/dev/null
echo "built $out/opentag-engine-${pkgver}-linux-${arch}.deb"

# ---- rpm ----
if command -v rpmbuild >/dev/null 2>&1; then
    top=$work/rpm; stage "$top/payload"
    mkdir -p "$top"/{BUILD,RPMS,SPECS,SRPMS}
    spec=$top/SPECS/opentag-engine.spec
    rpmver=${version%%-*}; rpmrel=1; [[ "$version" == *-* ]] && rpmrel="0.${version#*-}"
    {
        cat <<SPEC
Name: opentag-engine
Version: $rpmver
Release: $rpmrel
Summary: opentag PLC connectivity server
License: Apache-2.0
URL: https://github.com/openscada-projects/OpenTag
BuildArch: $rpmarch
AutoReqProv: no
%global _build_id_links none
%global debug_package %{nil}
%global __strip /bin/true
%description
Polls PLCs (Modbus, Logix, S7, OPC UA and more) and publishes the values to MQTT, Sparkplug B and an OPC UA server.
Installs the opentagd systemd service; you start it when you have set the broker.
%install
cp -a $top/payload/. %{buildroot}/
%files
/usr/bin/opentag-engine
/usr/lib/systemd/system/opentagd.service
/usr/share/opentag
%license /usr/share/doc/opentag-engine/LICENSE
%doc /usr/share/doc/opentag-engine/NOTICE
%pre
getent group opentag >/dev/null || groupadd --system opentag
getent passwd opentag >/dev/null || useradd --system --gid opentag --home-dir /var/lib/opentag --no-create-home --shell /usr/sbin/nologin opentag
exit 0
%post
SPEC
        sed '1,/^set -e$/d' "$here/postinstall.sh"
        echo '%preun'; sed '1,/^set -e$/d' "$here/preremove.sh"
        echo '%postun'; sed '1,/^set -e$/d' "$here/postremove.sh"
    } > "$spec"
    rpmbuild --define "_topdir $top" --define "_rpmdir $out" --define "_rpmfilename %%{NAME}-%%{VERSION}-%%{RELEASE}.%%{ARCH}.rpm" -bb "$spec" >/dev/null
    echo "built $(ls "$out"/opentag-engine-*."$rpmarch".rpm)"
else
    echo "rpmbuild not installed: rpm skipped" >&2
fi
