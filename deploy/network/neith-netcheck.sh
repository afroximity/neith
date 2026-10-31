#!/bin/sh
# Non-destructive health check for the Neith device LAN. No root needed.
IF=enp129s0
LEASES=/var/lib/misc/dnsmasq.neith.leases
ok()   { printf '  [ OK ] %s\n' "$*"; }
bad()  { printf '  [FAIL] %s\n' "$*"; }
info() { printf '  [info] %s\n' "$*"; }

echo "== Host"
r=$(ip route show default | head -1)
case "$r" in *wlp130s0f0*) ok "default route via Wi-Fi: $r";; *) bad "default route: ${r:-none}";; esac
ip route show default | grep -q "dev $IF" && bad "default route on $IF (should never happen)"
ping -c1 -W2 1.1.1.1 >/dev/null 2>&1 && ok "internet reachable" || bad "internet unreachable"

echo "== Device LAN ($IF)"
[ "$(cat /sys/class/net/$IF/carrier 2>/dev/null)" = 1 ] && ok "link up ($(cat /sys/class/net/$IF/speed)Mb/s)" || bad "no carrier: check cable/switch power"
ip -br -4 addr show $IF | grep -q '10.10.10.1/24' && ok "10.10.10.1/24 assigned" || bad "10.10.10.1 missing: nmcli connection up neith-lan"
info "NM profile: $(nmcli -t -f GENERAL.CONNECTION dev show $IF | cut -d: -f2)"
systemctl is-active --quiet neith-dhcp && ok "neith-dhcp.service active" || bad "neith-dhcp.service not active"

echo "== Devices"
check() { # name ip [tcp-port]
  if ping -c1 -W1 "$2" >/dev/null 2>&1; then ok "$1 $2 answers ping ($(ip neigh show "$2" | awk '{print $5}'))"
  else bad "$1 $2 no ping reply"; fi
  [ -n "${3:-}" ] && { timeout 2 bash -c ">/dev/tcp/$2/$3" 2>/dev/null && ok "$1 tcp/$3 open" || bad "$1 tcp/$3 closed"; }
}
check HT802 10.10.10.2 80
check Xprinter 10.10.10.3 9100

echo "== DHCP leases"
[ -r "$LEASES" ] && { [ -s "$LEASES" ] && sed 's/^/  /' "$LEASES" || info "no leases"; } || info "$LEASES not readable"

echo "== Printer status (DLE EOT over tcp/9100; prints nothing)"
python3 -I - <<'PY' 2>/dev/null || bad "no status reply from 10.10.10.3:9100"
import socket
s = socket.create_connection(("10.10.10.3", 9100), timeout=3)
r = []
for n in (1, 2, 3, 4):
    s.sendall(bytes([0x10, 0x04, n])); r.append(s.recv(1)[0])
online = not r[0] & 0x08; cover = r[1] & 0x04; err = r[2] & 0x6c; paper = r[3] & 0x60
print("  [%s] online=%s cover_open=%s error=%s paper_out=%s (raw %s)" % (
    " OK " if online and not (cover or err or paper) else "FAIL",
    online, bool(cover), bool(err), bool(paper), " ".join("%02x" % b for b in r)))
PY
