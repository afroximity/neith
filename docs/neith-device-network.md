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
| Isolation | Devices have no gateway and the PC does no NAT, so LAN traffic can't reach the internet. `ip_forward=1` (Docker) and, checked by the owner 2026-10-31, the FORWARD policy is **ACCEPT** on Docker 29 (`-P FORWARD ACCEPT`, then `DOCKER-USER`, `DOCKER-FORWARD`), not the DROP older Docker set. So a device that learned a gateway by hand could get packets forwarded (unanswered, since nothing NATs them). Closed with `neith-forward-guard.sh`: `DOCKER-USER -i enp129s0 -m conntrack --ctstate NEW -j DROP`, installed by the installer as `neith-forward-guard.service`. Container → device traffic is unaffected (replies are ESTABLISHED). |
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
- Forward guard: `/etc/neith/neith-forward-guard.sh` + `neith-forward-guard.service` (oneshot after docker.service), see section 5. Added 2026-10-31; the owner runs `sudo deploy/network/install-neith-dhcp.sh` again to install it.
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
- Verified through Neith on 2026-10-31 with owner authorization: `docker compose up -d --build --wait` → `machinectl instruments` (`printer-1 escpos tcp-raw`) → injected event `a1c3e5f7-…` → `delivered`, one attempt, no error; reinjection `deduplicated`; stack stopped. The owner confirms the paper output (one receipt).

## 9. HT802 facts and remaining SIP/PBX work

Roadmap context: telephony is M4 (hardware-free Asterisk/softphone lab) and then M5 (real analog phone; the roadmap names an HT801, the owner has an HT802). Nothing below authorizes starting those milestones early.

### What was read on 2026-10-31 (admin login, read-only, config exported)

- Product `HT802V2` (Grandstream), MAC `EC74D7FA6FC6`, Vue web UI build `1770202008296` (2026-02-04). Firmware string not read yet (Status page in the UI).
- Admin credentials: the owner provided them; they live in the untracked `.env` as `HT802_ADMIN_USER` / `HT802_ADMIN_PASSWORD`. Never copy them into the repository or logs. `default_auth` is `false`, so the factory password has already been changed.
- FXS port 1 is **unconfigured**: no SIP server (`P47`), no user/auth ID (`P35`/`P36`), account inactive (`P271=0`). Network: DHCP (`P8=0`). NTP `pool.ntp.org` (unreachable; clock reads 2026-03-18). Provisioning idle ("Downloading file from url" last status, no server reachable). No SIP trace, no core dump.
- Backups in untracked `var/ht802/`: `ht802-config.bin` (plain `P<n>=value` text, 1799 lines), `ht802-config.xml` (XML provisioning format, importable through the web UI or a provisioning server), `ht802-export.txt` (encrypted vendor export). Re-export before any configuration change; this is the "backup config export" deliverable of M5.
- Web API (lighttpd, HTTPS, self-signed): `POST /cgi-bin/dologin` with form fields `username` and `P2=base64(password)` returns `{"response":"success","body":{"session_token":…,"role":"admin"}}` and sets a `session_id` cookie. Later calls are `POST` with the token appended as a `session_token` form field (GET with `?session_token=` is rejected except for the download endpoints, which need the cookie too). Read values: `POST /cgi-bin/api.values.get` with `request=P47:P35:…`; write: `POST /cgi-bin/api.values.post` with `P<n>=…&update=1` (or `apply=1`). Other useful endpoints: `api-get_system_base_info`, `api-get_time`, `api-get_sip`, `download_cfg`, `download_cfg_xml`, `dologout`. `unit_reset` exists; never call it. A small client lives in the agent's scratch area only; port it to `scripts/` when M5 needs it.

### M4/M5 plan notes

1. **Peer:** Asterisk (or FreeSWITCH) on the PC. The HT802 will register to `10.10.10.1`. **Decision for the M4 ADR:** Asterisk must bind on the host's `10.10.10.1` (Compose `network_mode: host`, or a macvlan on `enp129s0`). Behind the default Docker bridge the HT802 cannot reach it (no published SIP/RTP port range, and SIP over NAT is fragile). The softphone test in M4 should already use that network layout so M5 only adds the HT802 account.
2. **Control model:** ring = INVITE from Asterisk to the FXS1 account; pick-up/dial = INVITE from the HT802 (set Offhook Auto-Dial so lifting the handset calls a fixed Neith extension); audio = RTP G.711 both ways; DTMF RFC2833; hang-up = BYE. Caller-ID (FSK) goes to the phone only if it has a display.
3. **Time:** serve NTP from `10.10.10.1` (chrony `allow 10.10.10.0/24`), set `P30=10.10.10.1` and `dhcp-option=option:ntp-server,10.10.10.1`. Only needed if HT802 logs/caller-ID time matter.
4. **Firmware updates** need internet: temporary route, or manual upload via the web UI.
5. **Second FXS port** is free for a second phone later (e.g. a rotary set), same model as a second instrument.

### 9.1 Telephone spike (2026-10-31)

Owner asked for a quick proof: "can you call me and say something?" Done the same day, outside milestone scope, with `deploy/pbx-spike/` (Asterisk 20 from the Ubuntu 24.04 package in a `network_mode: host` container, bound to `10.10.10.1:5060`; espeak-ng Turkish greeting band-limited and resampled to 8 kHz; a call file rings `PJSIP/ht802-1`, plays the greeting on answer, hangs up). The Harel phone rang, was answered, and the greeting played. Dialling `1` from the handset plays the same greeting (dialplan context `neith`).

HT802 FXS1 is now configured: `P271=1` (account active), `P47=10.10.10.1`, `P35`/`P36`=`ht802-1`, `P34` = `NEITH_SIP_PASSWORD` from `.env`, `P3=Harel`, `P31=1`, `P130=0` (UDP), `P32=1` (register expiration 1 minute, so a PBX restart is recovered quickly; Asterisk keeps no contact across container restarts). Caller ID scheme `P853` left at default `0`; `P4921` shows the registration state, `P4901` the hook state.

Web API facts learned: `api.values.post` takes the `P…` fields plus `update=1` (save) or `apply=1` (apply); every POST returns a new `token` in the body that replaces `session_token` for the next request (reusing the old one gives `invalid session`). Setting an account active with `apply=1` re-registers; toggling `P271` off/on forces a fresh REGISTER. The V2 UI maps FXS1 account fields in `app.<build>.js` (`{lang:"lan5019",p:"P47"}` style); FXS2 uses `P7xx` (`P747`, `P735`, `P736`, `P734`, `P703`).

Run / stop the spike from the repo root:

```sh
docker compose --env-file .env -f deploy/pbx-spike/compose.yaml up -d --build
deploy/pbx-spike/call.sh
docker compose --env-file .env -f deploy/pbx-spike/compose.yaml down
```

`deploy/pbx-spike/say.sh "<Turkish text>"` renders a new file with espeak-ng inside the container and rings the phone with it (dialplan extension `say`, file name passed through the call file's `Set: NEITH_FILE=`). Verified by the owner on 2026-10-31: audio clear, and the Harel display showed **NEITH**, so the default caller-ID scheme (`P853=0`) works with this phone. Observed timings: ring to answer a few seconds; the HT802 re-registers within about 15 s after a PBX restart with `P32=1`. **Since M4 the spike is retired** (the HT802 registers to `deploy/telephony` on the same host port, so the spike PBX can no longer reach it and must stay stopped); `say.sh` is now a wrapper around `machinectl call phone-1 "<text>" [--urgent]`.

Facts for M4/M5 design:

- PBX on the host network bound to `10.10.10.1` is confirmed as the workable layout (the HT802 cannot reach a bridge-networked container).
- Asterisk's Ubuntu package reads sounds from `/usr/share/asterisk/sounds` (`astdatadir`), not `/var/lib/asterisk/sounds`; 8 kHz 16-bit mono WAV plays as `slin` without transcoding issues on PCMU.
- Asterisk keeps PJSIP contacts in its in-memory astdb inside the container; a restart loses them until the phone re-registers, hence the 1-minute registration expiry. Persisting `/var/lib/asterisk/astdb.sqlite3` would avoid it.
- Call files (`/var/spool/asterisk/outgoing`) are enough for one-shot outbound calls with caller ID and channel variables; AMI or ARI is only needed for interactive flows (M6).
- espeak-ng's Turkish voice is intelligible on the line and already sounds "robotic"; it is an acceptable placeholder until the M4 TTS preset (Piper) is chosen by ear.
- Harmless warnings in the log: `Unable to lookup 'pop-os'` (container hostname), PostgreSQL/TDS/phoneprov modules declining to load.

M4 still owns the real design (TTS pipeline, call lifecycle, fixtures, tests); the spike only proves the hardware path and the HT802 parameter map.

### 9.2 Telephony service (M4+M5 batch 1, ADR 009)

`deploy/telephony/` replaces the spike at integration (same host-network layout; stop the spike first, both want `10.10.10.1:5060` and `127.0.0.1:5038`). Listeners on the host:

| Socket | Bound to | Purpose |
| --- | --- | --- |
| UDP 5060 (`NEITH_SIP_LAN_BIND`) | `10.10.10.1` only | SIP for `ht802-1` (HT802 FXS1, unchanged settings) |
| UDP 5060 (`NEITH_SIP_LO_BIND`) | `127.0.0.1` only | SIP for `lab-1` (softphone test double) |
| UDP 10000-10100 | endpoint media address (`10.10.10.1` or `127.0.0.1`) | RTP, per call |
| TCP 5038 (`NEITH_AMI_PORT`) | `127.0.0.1` only | AMI, user `neith`, `NEITH_AMI_SECRET` |
| `var/run/telephony.sock` | Unix socket, 0600, `NEITH_UID` | Neith core → `neith-telephony` |

Never `0.0.0.0` for SIP (the entrypoint refuses it). pjproject's DNS resolver also holds two UDP client sockets on random ephemeral ports (spike too); they only take replies to its own queries. The HT802 needs no change: it keeps registering to `10.10.10.1:5060` with `ht802-1` / `NEITH_SIP_PASSWORD`. The softphone lab (`deploy/telephony/lab/run-lab.sh`) runs with the LAN transport disabled on other ports (5160/5138/...), so it can run next to the spike or the production service and can never ring the Harel phone.

## 10. Troubleshooting

| Symptom | Check |
|---|---|
| No link | `cat /sys/class/net/enp129s0/carrier` should be 1. Check switch power and cable. |
| PC has no 10.10.10.1 | `nmcli -f NAME,DEVICE c show --active`. If `Wired connection 1` is active instead: `nmcli connection up neith-lan`. |
| Device gets no IP | `systemctl status neith-dhcp`, `journalctl -u neith-dhcp -f`, then power-cycle the device. No DISCOVER in the log means a layer-1/2 problem. |
| Unknown device, unknown MAC | Look in the leases file (pool .100-.199), or `ip neigh show dev enp129s0`. Fully passive capture: `sudo tcpdump -eni enp129s0 port 67 or arp`. |
| HT802 admin login fails | Credentials in `.env`; the device locks out after repeated failures (`api-get_lockouts`). Wait, then retry. |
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
