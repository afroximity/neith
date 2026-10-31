#!/bin/sh
set -eu
: "${NEITH_SIP_PASSWORD:?set NEITH_SIP_PASSWORD}"
TEXT="${NEITH_HELLO_TEXT:-Merhaba Oğuzhan. Ben Neith. Bu benim ilk aramam. Yazıcı ve telefon hattı çalışıyor. Seni dinliyorum.}"
cp /opt/neith-asterisk/*.conf /etc/asterisk/
sed -i "s|__SIP_PASSWORD__|$NEITH_SIP_PASSWORD|" /etc/asterisk/pjsip.conf
chmod 600 /etc/asterisk/pjsip.conf
espeak-ng -v tr -s 140 -p 30 -a 180 -w /tmp/hello.wav "$TEXT"
# Band-limit like a phone line, then 8 kHz 16-bit mono for Playback().
mkdir -p /usr/share/asterisk/sounds /var/lib/asterisk/sounds
sox /tmp/hello.wav -r 8000 -c 1 -b 16 /usr/share/asterisk/sounds/neith-hello.wav sinc 300-3400 gain -n -3
cp /usr/share/asterisk/sounds/neith-hello.wav /var/lib/asterisk/sounds/neith-hello.wav
mkdir -p /var/spool/asterisk/outgoing
exec asterisk -f -vvv
