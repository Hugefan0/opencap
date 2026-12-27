#!/bin/bash
# Install, upgrade, remove and purge a package and check what each step leaves behind. Run as root, on a disposable
# machine or container:  deploy/linux/test-package.sh <package.deb|package.rpm>
# CI runs it on the runner (deb) and in a Fedora container (rpm): .github/workflows/linux-packages.yml.
set -euo pipefail
pkg=${1:?package file}
case "$pkg" in
    *.deb) install_cmd() { dpkg -i "$pkg" >/dev/null; }; remove_cmd() { dpkg -r opentag-engine >/dev/null; }; purge_cmd() { dpkg -P opentag-engine >/dev/null; } ;;
    *.rpm) install_cmd() { rpm -U --replacepkgs "$pkg" >/dev/null; }; remove_cmd() { rpm -e opentag-engine; }; purge_cmd() { rpm -e opentag-engine; rm -rf /etc/opentag /var/lib/opentag; userdel opentag 2>/dev/null || true; } ;;
    *) echo "unknown package type" >&2; exit 2 ;;
esac
fail() { echo "FAIL: $*" >&2; exit 1; }
check() { local what=$1; shift; "$@" || fail "$what"; echo "ok: $what"; }
mode() { stat -c '%a %U:%G' "$1"; }
as_opentag() { setpriv --reuid opentag --regid opentag --clear-groups "$@"; }
has_marker() { test "$(as_opentag /usr/bin/opentag-engine config get instance --config /etc/opentag)" = package-test; }
export -f as_opentag

install_cmd
check "binary installed"          test -x /usr/bin/opentag-engine
check "unit installed"            test -f /usr/lib/systemd/system/opentagd.service -o -f /lib/systemd/system/opentagd.service
check "unit points at /usr/bin"   grep -q '^ExecStart=/usr/bin/opentag-engine run' /usr/lib/systemd/system/opentagd.service
check "opentag user exists"       bash -c "getent passwd opentag >/dev/null"
check "configuration written"     test -s /etc/opentag/opentag.db
check "config is sticky 1775"     test "$(mode /etc/opentag)" = "1775 root:opentag"
check "env file is 0640 root:opentag" test "$(mode /etc/opentag/opentag.env)" = "640 root:opentag"
check "only the service opens it"  test "$(mode /etc/opentag/opentag.db)" = "600 opentag:opentag"
check "root changes a setting"    /usr/bin/opentag-engine config set instance package-test --config /etc/opentag
check "it still belongs to opentag" test "$(mode /etc/opentag/opentag.db)" = "600 opentag:opentag"
check "the service reads it"      has_marker
check "the service changes it"    bash -c "as_opentag /usr/bin/opentag-engine config set log_level DEBUG --config /etc/opentag"
check "outbox directory"          test "$(mode /var/lib/opentag)" = "750 opentag:opentag"
check "example config shipped"    test -s /usr/share/opentag/example-config/project.json
check "binary runs"               /usr/bin/opentag-engine --version
# root makes the first account of the node, and the service has to be able to read the file (RFC 0005 section 8)
check "root adds an account"      bash -c "printf 'a test password' | /usr/bin/opentag-engine user add tester --role admin --password-stdin --config /etc/opentag"
check "accounts belong to opentag" test "$(mode /etc/opentag/users.json)" = "600 opentag:opentag"
check "their lock does too"       test "$(mode /etc/opentag/users.json.lock)" = "600 opentag:opentag"
check "the service reads them"    bash -c "as_opentag /usr/bin/opentag-engine user list --config /etc/opentag | grep -q '^tester .*admin'"
check "the service changes them"  bash -c "printf 'another password' | as_opentag /usr/bin/opentag-engine user password tester --password-stdin --config /etc/opentag"
if [ -d /run/systemd/system ]; then
    check "not started by install" bash -c '! systemctl is-active --quiet opentagd.service'
    check "unit verifies" systemd-analyze verify /usr/lib/systemd/system/opentagd.service
fi

# an upgrade (same file again) keeps the operator's edits and secrets
# (write a new file and move it over: fs.protected_regular refuses O_CREAT on files of other users in a sticky directory)
echo "OPENTAG_MQTT_PASSWORD=keep-me" > /root/env.new && mv -f /root/env.new /etc/opentag/opentag.env
install_cmd
check "upgrade keeps the config"   has_marker
check "upgrade keeps opentag.env"  grep -q keep-me /etc/opentag/opentag.env
check "upgrade keeps the accounts" grep -q tester /etc/opentag/users.json

# remove keeps the data and the user; a reinstall finds them
remove_cmd
check "remove deletes the binary"  test ! -e /usr/bin/opentag-engine
check "remove keeps the config"    test -s /etc/opentag/opentag.db
check "remove keeps the accounts"  grep -q tester /etc/opentag/users.json
check "remove keeps the user"      bash -c "getent passwd opentag >/dev/null"
install_cmd
check "reinstall keeps the config" has_marker

# the files of version 2 stay what they are until the engine starts, and no new configuration is put beside them
/usr/bin/opentag-engine config export --out /root/version-2 --config /etc/opentag >/dev/null
install -m 0644 -o opentag -g opentag /root/version-2/project.json /root/version-2/node.yaml /etc/opentag/
mv /etc/opentag/opentag.db /root/opentag.db.new
install_cmd
check "version 2 is not replaced"  test ! -e /etc/opentag/opentag.db
check "its files are read"         has_marker

# purge removes everything
purge_cmd
check "purge deletes the config"   test ! -e /etc/opentag
check "purge deletes the outbox"   test ! -e /var/lib/opentag
check "purge deletes the user"     bash -c '! getent passwd opentag >/dev/null'
echo "package test passed"
