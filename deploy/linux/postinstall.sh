#!/bin/sh
# Shared by the deb (postinst) and the rpm (%post). POSIX sh, no bashisms.
# Creates the service account, the directories and a first config; never overwrites what is there.
set -e

getent group opencap >/dev/null 2>&1 || groupadd --system opencap
if ! getent passwd opencap >/dev/null 2>&1; then
    useradd --system --gid opencap --home-dir /var/lib/opencap --no-create-home --shell /usr/sbin/nologin opencap
fi

# /etc/opencap is sticky (1775 root:opencap): the engine replaces its config files but not opencap.env.
install -d -m 1775 -o root -g opencap /etc/opencap
if [ ! -e /etc/opencap/project.json ] && [ ! -e /etc/opencap/node.yaml ]; then
    /usr/bin/opencap-engine init --config /etc/opencap >/dev/null
    chown opencap:opencap /etc/opencap/project.json /etc/opencap/node.yaml
    chmod 0664 /etc/opencap/project.json /etc/opencap/node.yaml
fi
if [ ! -e /etc/opencap/opencap.env ]; then
    install -m 0640 -o root -g opencap /usr/share/opencap/opencap.env.example /etc/opencap/opencap.env
fi
# the outbox lives here (store-and-forward); systemd's StateDirectory= also creates it on start
install -d -m 0750 -o opencap -g opencap /var/lib/opencap

if [ -d /run/systemd/system ]; then
    systemctl daemon-reload || true
    # an upgrade restarts a running service; a first install never starts one (it needs a broker and a token first)
    if systemctl is-active --quiet opencapd.service; then
        systemctl restart opencapd.service || true
    fi
fi
exit 0
