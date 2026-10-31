# Neith device network

Isolated Ethernet LAN for Neith's physical devices on the controller PC (Pop!_OS 24.04, NetworkManager 1.46). Set up and verified 2026-10-31.

## 1. Topology

```text
INTERNET
   |
Home router 192.168.0.1  (TURKSAT-KABLONET-A363-5G)
   | Wi-Fi
Linux PC "pop-os"  wlp130s0f0 192.168.0.49/24  <- only default route
   | enp129s0 10.10.10.1/24  (no gateway, no DNS, no NAT)
   | 100 Mb/s
TP-Link 5-port unmanaged switch
   +--- Grandstream HT802  10.10.10.2  (DHCP reservation)
   |       +--- FXS port -> Harel analog desk phone
   +--- Xprinter POS-80 LAN module  10.10.10.3  (static, raw ESC/POS on tcp/9100)
   +--- (future Ethernet devices: 10.10.10.10+ static, or DHCP pool .100-.199)
```

The printer used to be on USB (`1fc9:2016` -> `/dev/neith-printer-1`). On 2026-10-31 the owner moved it to the switch.

## 2. Interfaces

| Interface | Role | Address |
|---|---|---|
| `wlp130s0f0` | Internet (Wi-Fi), default route | 192.168.0.49/24 (DHCP from router) |
| `enp129s0` | Neith device LAN (Realtek RTL8126, link 100 Mb/s full) | 10.10.10.1/24 static, IPv6 link-local only |
| `docker0` | Docker default bridge (untouched) | 172.17.0.1/16 |
| `lxcbr0` | LXC bridge with its own dnsmasq (untouched) | 10.0.3.1/24 |

No VPN, WireGuard or Tailscale interfaces on this PC, so 10.10.10.0/24 has no conflicts.

## 3. IP plan

| Address | Device | How assigned |
|---|---|---|
| 10.10.10.1 | PC (`enp129s0`) | NetworkManager profile `neith-lan`, static |
| 10.10.10.2 | Grandstream HT802 | dnsmasq reservation by MAC |
| 10.10.10.3 | Xprinter POS-80 (LAN) | static, set on the printer's web page (no DHCP lease) |
| 10.10.10.10-99 | Future devices | static or add a reservation |
| 10.10.10.100-199 | DHCP pool for unknown devices | dnsmasq, 12 h leases |

## 4. MAC inventory

| Device | MAC | Notes |
|---|---|---|
| PC `enp129s0` | `34:5a:60:0c:48:27` | |
| PC `wlp130s0f0` | `28:a0:6b:d8:48:2f` | |
| Grandstream HT802 | `ec:74:d7:fa:6f:c6` | DHCP vendor class `HT8XXV2`; TLS cert CN `EC74D7FA6FC6` |
| Xprinter POS-80 LAN module | `00:61:d6:27:f4:bc` | "J-Speed Ethernet Interface Module"; same unit is USB `1fc9:2016`, serial `C53C026D3730` |

## 5. Connectivity results (2026-10-31)

| Test | Result |
|---|---|
| Internet before | default via 192.168.0.1 dev wlp130s0f0; ping 1.1.1.1 OK (~18 ms); HTTPS 200 |
| Internet after | identical default route; ping OK; HTTPS 200 |
| `enp129s0` | carrier up, 100 Mb/s, `10.10.10.1/24`, profile `neith-lan` |
| DHCP | HT802 DISCOVER -> ACK 10.10.10.2, 24 h lease. Options sent: netmask, broadcast, hostname, lease timers only (no option 3 router, no option 6 DNS) |
| HT802 ping | 0% loss, <1 ms |
| HT802 services | tcp/22 (dropbear SSH 2025.88), tcp/80 (redirects to HTTPS), tcp/443 (lighttpd 1.4.69, Vue web UI built 2026-02-04) |
| From containers | A `neith-dev` container on the default Docker bridge (172.17.0.2) connects to `10.10.10.2:443` and `:22`, so instruments in the Compose stack can reach LAN devices without extra network config. |
| Reconnect | `nmcli device disconnect/connect enp129s0`: `neith-lan` re-selected, dnsmasq kept serving, HT802 reachable again |
| Isolation | Devices have no gateway and the PC does no NAT, so LAN traffic can't reach the internet. Caveat: `ip_forward=1` (set by Docker), so containment of a device with a manually set gateway depends on the iptables FORWARD policy (normally DROP under Docker). **Pending: confirm `sudo iptables -S FORWARD`.** |
| Xprinter | Found on the LAN at its old router-era static `192.168.1.111/24` (gw `192.168.1.1`, DHCP off), reached through a temporary runtime address `192.168.1.10` on `enp129s0`. Changed on its web page to static `10.10.10.3/24`, gateway `0.0.0.0`, and restarted. Now answers ping (<1 ms); tcp/80, 4000, 9100 open. `DLE EOT 1-4` over tcp/9100 returns `16 12 12 12` (online, cover closed, no error, paper present) from both host and container. Temporary address removed (`nmcli device reapply`). A 3-minute capture over the restart saw no DHCP or gratuitous ARP from it. |
| Reboot | Not tested (avoided rebooting). Persistence relies on `neith-lan` autoconnect (priority 100) and `neith-dhcp.service` being enabled. |

Rerun everything with `deploy/network/neith-netcheck.sh` (no root needed).

## 6. Configuration commands

NetworkManager profile (run as the desktop user, no sudo needed). `Wired connection 1` and the Wi-Fi profile were not modified.

```sh
nmcli connection add type ethernet con-name neith-lan ifname enp129s0 \
  connection.autoconnect yes connection.autoconnect-priority 100 \
  ipv4.method manual ipv4.addresses 10.10.10.1/24 ipv4.never-default yes \
  ipv4.ignore-auto-dns yes ipv4.ignore-auto-routes yes ipv4.may-fail no \
  ipv6.method link-local ipv6.never-default yes
nmcli connection up neith-lan
```

`ipv4.method shared` was deliberately not used because it adds NAT/masquerade. DNS is unaffected anyway: NetworkManager runs with `dns=none` (`/etc/NetworkManager/conf.d/00-dns-none.conf`) and `/etc/resolv.conf` points to the local resolver on 127.0.0.1.

DHCP server:

```sh
sudo deploy/network/install-neith-dhcp.sh
```

## 7. DHCP details

- Daemon: `dnsmasq` 2.90 from the already installed `dnsmasq-base` package. The full `dnsmasq` package is **not** installed, so there's no global service grabbing port 53.
- Unit: `/etc/systemd/system/neith-dhcp.service` (source `deploy/network/neith-dhcp.service`), enabled, runs as user `dnsmasq`.
- Config: `/etc/neith/dnsmasq-neith.conf` (source `deploy/network/dnsmasq-neith.conf`):
  - `port=0`: DNS disabled, DHCP only.
  - `interface=enp129s0` + `bind-dynamic`: the socket is bound to the device (`0.0.0.0%enp129s0:67`), so it coexists with LXC's dnsmasq on `lxcbr0` and survives the interface going down and up.
  - Empty `option:router` and `option:dns-server`: clients get no gateway or DNS.
  - Reservation `dhcp-host=ec:74:d7:fa:6f:c6,10.10.10.2,ht802,24h`.
- Leases: `/var/lib/misc/dnsmasq.neith.leases`
- Logs: `journalctl -u neith-dhcp` (`log-dhcp` shows the options requested and sent per client).

Add a device: append `dhcp-host=<mac>,<ip>,<name>,24h` to the repo copy, rerun the installer (or edit `/etc/neith/...` and `sudo systemctl restart neith-dhcp`), then power-cycle the device.

## 8. Printer access

The XPrinter POS-80 has both USB and an Ethernet module. It is now on the device LAN and Neith uses the `tcp-raw` transport from [ADR 003](decisions/003-instrument-model.md):

- Raw ESC/POS over TCP to `10.10.10.3:9100`. No CUPS queue and no driver. `DLE EOT n` (`10 04 01..04`) returns real-time status without printing, the TCP equivalent of the USB `LPGETSTATUS` used in [ADR 002](decisions/002-m1-printer-transport.md).
- Local `config/instruments.toml` (untracked) now has `transport = { kind = "tcp-raw", host = "10.10.10.3", port = 9100 }` for `printer-1`, with the same `escpos` 80 mm / `cp437` index 0 driver (it is the same printer, so the code-page probes still apply). `machinectl instruments` loads it as `printer-1 escpos tcp-raw`. Running Neith no longer needs `compose.printer.yaml`; containers reach the LAN via the default bridge.
- Module web page: `http://10.10.10.3/`. It speaks HTTP/0.9, so use `curl --http0.9`. Pages: Information, Configuration (static/DHCP, IP, mask, gateway), Printer Status, Printer Test, Restart. No login. Port 4000 is open too (likely the vendor's config tool; not used).
- The USB path (`/dev/neith-printer-1`, udev rule, `compose.printer.yaml`) is still valid if the cable goes back to USB.
- Not yet verified through Neith itself: an end-to-end print via `tcp-raw`. Physical output needs owner authorization (see AGENTS.md).

## 9. Remaining SIP/PBX work

Roadmap context: telephony is M4 (hardware-free Asterisk/softphone lab) and then M5 (real analog phone; the roadmap names an HT801, the owner has an HT802). Nothing below authorizes starting those milestones early.

The HT802 is an analog telephone adapter only: it converts each FXS port into a SIP user agent. It doesn't provide a PBX or registrar. To control the Harel phone, Neith needs a SIP peer:

1. **Admin access.** Model, firmware and port config are only visible after login at `https://10.10.10.2/`. Newer HT80x units ship with a unique admin password printed on the bottom label. The credentials are needed before anything else is read or changed.
2. **Read the current FXS port 1 config** (SIP server, user ID, auth ID, local SIP port, which defaults to UDP 5060 for FXS1, NAT/registration settings) before deciding anything. Don't overwrite existing working credentials without approval.
3. **Choose the SIP peer:** Asterisk or FreeSWITCH on 10.10.10.1 (most flexible), or a SIP library inside Neith. The HT802 would register to 10.10.10.1.
4. **Control model:**
   - *Ring the phone*: the peer sends an INVITE to the HT802 account. The phone rings, and when it's picked up the call is answered (caller ID via FSK/DTMF is configurable).
   - *Phone picked up / dialled*: the HT802 sends an INVITE with the dialled digits. "Offhook Auto-Dial" / hotline makes lifting the handset immediately call a fixed Neith extension.
   - *Audio*: RTP (G.711) between the HT802 and the peer, so Neith can play TTS or prompts and record speech. DTMF uses RFC2833.
   - *Hang-up*: BYE in either direction.
5. **Time:** the HT802 has no internet and no NTP server, and its clock reads March 2026. If caller-ID time or logs matter, serve NTP from 10.10.10.1 (chrony `allow 10.10.10.0/24`) and add `dhcp-option=option:ntp-server,10.10.10.1`.
6. **Firmware updates** need internet. Do them by temporarily giving it a path, or upload manually via the web UI.

## 10. Troubleshooting

| Symptom | Check |
|---|---|
| No link | `cat /sys/class/net/enp129s0/carrier` should be 1. Check switch power and cable. |
| PC has no 10.10.10.1 | `nmcli -f NAME,DEVICE c show --active`. If `Wired connection 1` is active instead: `nmcli connection up neith-lan`. |
| Device gets no IP | `systemctl status neith-dhcp`, `journalctl -u neith-dhcp -f`, then power-cycle the device. No DISCOVER in the log means a layer-1/2 problem. |
| Unknown device, unknown MAC | Look in the leases file (pool .100-.199), or `ip neigh show dev enp129s0`. Fully passive capture: `sudo tcpdump -eni enp129s0 port 67 or arp`. |
| HT802 IP unknown, no DHCP | Phone IVR: dial `***` on the Harel phone. The menu reads out the IP address (see the HT80x user guide for menu numbers). |
| Default route changed | `ip route show default` should only show `wlp130s0f0`. `neith-lan` has `never-default yes`. |
| Internet broken after changes | `nmcli connection down neith-lan`. If the internet comes back, report it as a bug; this setup should never affect it. |
| Printer missing | `ping 10.10.10.3`, then check its LAN LED and the switch port. It never sends DHCP or ARP by itself, so if its IP is unknown, print its settings page: power on while holding FEED. To reach it on another subnet temporarily: `nmcli device modify enp129s0 +ipv4.addresses <ip-in-that-subnet>/24`, then remove it with `nmcli device reapply enp129s0`. |

## 11. Rollback

```sh
# DHCP server
sudo systemctl disable --now neith-dhcp
sudo rm /etc/systemd/system/neith-dhcp.service /etc/neith/dnsmasq-neith.conf /var/lib/misc/dnsmasq.neith.leases
sudo rmdir /etc/neith
sudo systemctl daemon-reload

# Ethernet profile: falls back to the untouched "Wired connection 1" (DHCP client)
nmcli connection delete neith-lan
nmcli connection up "Wired connection 1"   # optional; it autoconnects anyway
```

The Wi-Fi profile, DNS, Docker, LXC and the printer udev rule were never modified, so they need no rollback. The HT802 config was not changed. It will just go back to sending DHCP requests nobody answers.

Printer: on `http://10.10.10.3/` -> Configuration, set static `192.168.1.111` / `255.255.255.0` / gateway `192.168.1.1`, Save, then Restart. Set `config/instruments.toml` back to the `usb-lp` line kept there as a comment if you return to USB.
