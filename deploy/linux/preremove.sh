#!/bin/sh
# deb prerm / rpm %preun. $1 is "remove"|"purge"|"upgrade" (deb) or the number of remaining installs (rpm).
set -e
case "$1" in
    upgrade|deconfigure|failed-upgrade|1|2) exit 0 ;;   # an upgrade keeps the service running
esac
if [ -d /run/systemd/system ]; then
    systemctl stop opencapd.service >/dev/null 2>&1 || true
    systemctl disable opencapd.service >/dev/null 2>&1 || true
fi
exit 0
