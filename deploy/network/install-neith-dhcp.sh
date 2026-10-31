#!/bin/sh
# Install and start the Neith device-LAN DHCP server. Run with sudo from this directory.
set -eu
cd "$(dirname "$0")"
install -d -m 755 /etc/neith
install -m 644 dnsmasq-neith.conf /etc/neith/dnsmasq-neith.conf
install -m 644 neith-dhcp.service /etc/systemd/system/neith-dhcp.service
install -m 755 neith-forward-guard.sh /etc/neith/neith-forward-guard.sh
install -m 644 neith-forward-guard.service /etc/systemd/system/neith-forward-guard.service
systemctl daemon-reload
systemctl enable --now neith-dhcp.service
systemctl enable --now neith-forward-guard.service
sleep 1
systemctl --no-pager --lines=5 status neith-dhcp.service
echo "--- FORWARD policy (ACCEPT on Docker 29; the guard rule below covers it):"
iptables -S FORWARD | head -3
iptables -S DOCKER-USER
