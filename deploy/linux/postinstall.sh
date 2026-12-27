#!/bin/sh
# Shared by the deb (postinst) and the rpm (%post). POSIX sh, no bashisms.
# Creates the service account, the directories and a first config; never overwrites what is there.
set -e

getent group opentag >/dev/null 2>&1 || groupadd --system opentag
if ! getent passwd opentag >/dev/null 2>&1; then
    useradd --system --gid opentag --home-dir /var/lib/opentag --no-create-home --shell /usr/sbin/nologin opentag
fi

# /etc/opentag is sticky (1775 root:opentag): the engine replaces its config files but not opentag.env.
install -d -m 1775 -o root -g opentag /etc/opentag
# The configuration is in opentag.db; the engine moves the project.json and node.yaml of an older version into it when it starts.
if [ ! -e /etc/opentag/opentag.db ] && [ ! -e /etc/opentag/project.json ] && [ ! -e /etc/opentag/node.yaml ]; then
    /usr/bin/opentag-engine init --config /etc/opentag >/dev/null
    chown opentag:opentag /etc/opentag/opentag.db
fi
if [ ! -e /etc/opentag/opentag.env ]; then
    install -m 0640 -o root -g opentag /usr/share/opentag/opentag.env.example /etc/opentag/opentag.env
fi
# the outbox lives here (store-and-forward); systemd's StateDirectory= also creates it on start
install -d -m 0750 -o opentag -g opentag /var/lib/opentag

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
    # an upgrade restarts a running service; a first install never starts one (it needs a broker first)
    if systemctl is-active --quiet opentagd.service; then
        systemctl restart opentagd.service || true
    fi
fi
exit 0
