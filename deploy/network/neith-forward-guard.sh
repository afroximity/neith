#!/bin/sh
# Drop any NEW forwarded flow that enters from the device LAN. Run with sudo.
# Why: on this host Docker 29 leaves the FORWARD policy at ACCEPT (checked
# 2026-10-31: `-P FORWARD ACCEPT`, then DOCKER-USER and DOCKER-FORWARD) and
# ip_forward=1, so a device that somehow learns a gateway could have its packets
# forwarded out of the Wi-Fi interface. Devices get no gateway from our DHCP, so
# this is belt and braces. DOCKER-USER is evaluated first and Docker never
# flushes it. Replies to container -> device connections are ESTABLISHED and
# still pass, so Neith containers keep reaching the printer and the HT802.
# Re-run after a Docker reinstall; rules do not survive a reboot unless this
# script is run again (see neith-forward-guard.service for that).
set -eu
IF=enp129s0
RULE="DOCKER-USER -i $IF -m conntrack --ctstate NEW -j DROP"
if ! iptables -C $RULE 2>/dev/null; then
  iptables -I $RULE
fi
iptables -S DOCKER-USER
