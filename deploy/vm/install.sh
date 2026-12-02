#!/bin/bash
# Install or update the Miracast receiver with its web panel on the VM (Ubuntu).
# Run as root from the unpacked package: sudo bash install.sh [allowed-subnet ...]
# Follows the layout of the other services on the Plintus VM:
#   /opt/acermiracast            program (root-owned, read-only for the service)
#   /etc/acermiracast/config.json settings (kept on update)
#   /var/lib/acermiracast        what is set up in the panel (systemd StateDirectory, kept on update)
#   user acermiracast            unprivileged service account
#   acermiracast.service         systemd unit
set -euo pipefail
cd "$(dirname "$0")"

SUBNETS=("$@")
[ ${#SUBNETS[@]} -gt 0 ] || SUBNETS=(10.21.0.0/24 192.168.2.0/24)

# ffmpeg is optional: the panel preview and the fallback re-encoding use it; the projector
# gets the source's H.264 directly.
if ! command -v ffmpeg >/dev/null; then
	echo "== ffmpeg fehlt, pruefe die Installation"
	apt-get update -qq
	PLAN="$(apt-get install -s --no-install-recommends ffmpeg)"
	# Only brand-new packages are acceptable: no removals, no upgrades of what is installed.
	if echo "$PLAN" | grep -Eq '^(Remv |Inst [^ ]+ \[)'; then
		echo "WARNUNG: ffmpeg wuerde vorhandene Pakete aendern, wird nicht installiert (keine Vorschau)" >&2
	else
		DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends ffmpeg
	fi
fi
command -v ffmpeg >/dev/null && ffmpeg -version | head -n 1

id acermiracast >/dev/null 2>&1 || useradd --system --home-dir /var/lib/acermiracast \
	--no-create-home --shell /usr/sbin/nologin acermiracast

install -d -m 755 /opt/acermiracast /etc/acermiracast
install -m 755 acermiracast /opt/acermiracast/acermiracast
# files of the former Python version
rm -f /opt/acermiracast/miracast_sink.py /opt/acermiracast/mice_listen.py /opt/acermiracast/panel.py \
	/opt/acermiracast/panel.html /opt/acermiracast/ezdisplay.py
rm -rf /opt/acermiracast/__pycache__
# installed version, read by the Plintus hub (updates)
if [ -f VERSION ]; then install -m 644 VERSION /opt/acermiracast/VERSION; fi
if [ ! -f /etc/acermiracast/config.json ]; then
	install -m 644 config.json /etc/acermiracast/config.json
	echo "== neue Konfiguration /etc/acermiracast/config.json"
else
	# keep what is set on the VM; only add keys that are new in this version (or still empty)
	python3 - <<'PY_END'
import json
path = "/etc/acermiracast/config.json"
current = json.load(open(path))
added = [k for k, v in json.load(open("config.json")).items()
         if current.get(k, "") == "" and v != "" and not current.update({k: v})]
if added:
    json.dump(current, open(path, "w"), indent=2)
    print("== Konfiguration ergaenzt:", ", ".join(added))
PY_END
fi

install -m 644 acermiracast.service /etc/systemd/system/acermiracast.service
systemctl daemon-reload
systemctl enable -q acermiracast.service
systemctl restart acermiracast.service

if ufw status | grep -q '^Status: active'; then
	for net in "${SUBNETS[@]}"; do
		ufw allow from "$net" to any port 8445 proto tcp comment 'acermiracast panel' >/dev/null
		ufw allow from "$net" to any port 7250 proto tcp comment 'acermiracast' >/dev/null
		# one RTP port per Win+K laptop projecting at the same time (main.rs, MAX_WINK)
		ufw allow from "$net" to any port 50000:50003 proto udp comment 'acermiracast video' >/dev/null
	done
fi

sleep 2
echo "== Dienst: $(systemctl is-active acermiracast.service)"
ss -tulnH | awk '{print $1, $5}' | grep -E ':(8445|7250)$' || true
journalctl -u acermiracast.service -n 6 --no-pager -o cat
