#!/bin/sh
# deb postrm / rpm %postun. The project data, the outbox and the opencap user survive remove; only `apt purge`
# deletes them, so a reinstall never loses messages the broker has not acknowledged.
set -e
if [ -d /run/systemd/system ]; then
    systemctl daemon-reload >/dev/null 2>&1 || true
fi
if [ "$1" = purge ]; then
    rm -rf /var/lib/opencap /etc/opencap
    if getent passwd opencap >/dev/null 2>&1; then userdel opencap >/dev/null 2>&1 || true; fi
fi
exit 0
