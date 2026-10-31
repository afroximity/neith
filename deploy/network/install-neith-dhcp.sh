#!/bin/sh
# Install and start the Neith device-LAN DHCP server. Run with sudo from this directory.
set -eu
cd "$(dirname "$0")"
install -d -m 755 /etc/neith
install -m 644 dnsmasq-neith.conf /etc/neith/dnsmasq-neith.conf
install -m 644 neith-dhcp.service /etc/systemd/system/neith-dhcp.service
systemctl daemon-reload
systemctl enable --now neith-dhcp.service
sleep 1
systemctl --no-pager --lines=5 status neith-dhcp.service
echo "--- FORWARD chain policy (expect DROP from Docker):"
iptables -S FORWARD | head -3
