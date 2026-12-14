#!/bin/bash
# Install, upgrade, remove and purge a package and check what each step leaves behind. Run as root, on a disposable
# machine or container:  deploy/linux/test-package.sh <package.deb|package.rpm>
# CI runs it on the runner (deb) and in a Fedora container (rpm): .github/workflows/linux-packages.yml.
set -euo pipefail
pkg=${1:?package file}
case "$pkg" in
    *.deb) install_cmd() { dpkg -i "$pkg" >/dev/null; }; remove_cmd() { dpkg -r opencap-engine >/dev/null; }; purge_cmd() { dpkg -P opencap-engine >/dev/null; } ;;
    *.rpm) install_cmd() { rpm -U --replacepkgs "$pkg" >/dev/null; }; remove_cmd() { rpm -e opencap-engine; }; purge_cmd() { rpm -e opencap-engine; rm -rf /etc/opencap /var/lib/opencap; userdel opencap 2>/dev/null || true; } ;;
    *) echo "unknown package type" >&2; exit 2 ;;
esac
fail() { echo "FAIL: $*" >&2; exit 1; }
check() { local what=$1; shift; "$@" || fail "$what"; echo "ok: $what"; }
mode() { stat -c '%a %U:%G' "$1"; }

install_cmd
check "binary installed"          test -x /usr/bin/opencap-engine
check "unit installed"            test -f /usr/lib/systemd/system/opencapd.service -o -f /lib/systemd/system/opencapd.service
check "unit points at /usr/bin"   grep -q '^ExecStart=/usr/bin/opencap-engine run' /usr/lib/systemd/system/opencapd.service
check "opencap user exists"       bash -c "getent passwd opencap >/dev/null"
check "project.json written"      test -s /etc/opencap/project.json
check "node.yaml written"         test -s /etc/opencap/node.yaml
check "config is sticky 1775"     test "$(mode /etc/opencap)" = "1775 root:opencap"
check "env file is 0640 root:opencap" test "$(mode /etc/opencap/opencap.env)" = "640 root:opencap"
check "config owned by opencap"   test "$(stat -c %U /etc/opencap/project.json)" = opencap
check "outbox directory"          test "$(mode /var/lib/opencap)" = "750 opencap:opencap"
check "example config shipped"    test -s /usr/share/opencap/example-config/project.json
check "binary runs"               /usr/bin/opencap-engine --version
if [ -d /run/systemd/system ]; then
    check "not started by install" bash -c '! systemctl is-active --quiet opencapd.service'
    check "unit verifies" systemd-analyze verify /usr/lib/systemd/system/opencapd.service
fi

# an upgrade (same file again) keeps the operator's edits and secrets
# (write a new file and move it over: fs.protected_regular refuses O_CREAT on files of other users in a sticky directory)
echo "OPENCAP_API_TOKEN=keep-me" > /root/env.new && mv -f /root/env.new /etc/opencap/opencap.env
echo '{"marker": true}' > /root/project.new && mv -f /root/project.new /etc/opencap/project.json
install_cmd
check "upgrade keeps project.json" grep -q marker /etc/opencap/project.json
check "upgrade keeps opencap.env"  grep -q keep-me /etc/opencap/opencap.env

# remove keeps the data and the user; a reinstall finds them
remove_cmd
check "remove deletes the binary"  test ! -e /usr/bin/opencap-engine
check "remove keeps the config"    grep -q marker /etc/opencap/project.json
check "remove keeps the user"      bash -c "getent passwd opencap >/dev/null"
install_cmd
check "reinstall keeps the config" grep -q marker /etc/opencap/project.json

# purge removes everything
purge_cmd
check "purge deletes the config"   test ! -e /etc/opencap
check "purge deletes the outbox"   test ! -e /var/lib/opencap
check "purge deletes the user"     bash -c '! getent passwd opencap >/dev/null'
echo "package test passed"
