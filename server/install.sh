#!/usr/bin/env bash
# Install or update the homesh server as a systemd service. Run it on the
# server, as root, with the binary built on your PC (see "Start the server"
# in ../README.md):
#
#   sudo ./install.sh homesh                  # install, or update to this binary
#   sudo ./install.sh homesh --usb off        # W5500 gateway: don't look on USB
#   sudo ./install.sh homesh --secrets ~/old-secrets   # first install: keep an
#                                             # existing server key and approvals
#   sudo ./install.sh homesh --listen 0.0.0.0:9000
#
# It installs the binary as /usr/local/bin/homesh, makes a `homesh` system
# user, writes /etc/systemd/system/homesh.service (data and secrets in
# /var/lib/homesh), and (re)starts the service. Running it again updates the
# binary and the unit, and keeps the data and secrets.

set -euo pipefail

BIN_DST=/usr/local/bin/homesh
UNIT=/etc/systemd/system/homesh.service
STATE=/var/lib/homesh

usage() {
    sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'
    exit "${1:-0}"
}

bin=""
usb=""
listen=""
old_secrets=""
while [ $# -gt 0 ]; do
    case "$1" in
        -h|--help) usage ;;
        --usb) usb="${2:?--usb needs auto, off or a port}"; shift 2 ;;
        --listen) listen="${2:?--listen needs an address, like 0.0.0.0:9000}"; shift 2 ;;
        --secrets) old_secrets="${2:?--secrets needs a folder}"; shift 2 ;;
        -*) echo "unknown option: $1" >&2; usage 1 ;;
        *) [ -z "$bin" ] || { echo "one binary only" >&2; usage 1; }; bin="$1"; shift ;;
    esac
done

[ -n "$bin" ] || { echo "which binary? e.g. sudo $0 ./homesh" >&2; usage 1; }
[ "$(id -u)" -eq 0 ] || { echo "run as root: sudo $0 ..." >&2; exit 1; }
[ -f "$bin" ] || { echo "no such file: $bin" >&2; exit 1; }
# A bare name would be looked up on PATH: run the file here.
case "$bin" in */*) ;; *) bin="./$bin" ;; esac
command -v systemctl >/dev/null || { echo "needs systemd" >&2; exit 1; }

# Check the binary runs here before replacing anything (e.g. built for
# another architecture, or against a newer glibc).
if ! version=$("$bin" --version 2>&1); then
    echo "$bin doesn't run on this machine:" >&2
    echo "$version" >&2
    echo "build it with: cargo build --release --target $(uname -m)-unknown-linux-musl" >&2
    exit 1
fi
# An existing secrets folder is copied on the first install only.
if [ -n "$old_secrets" ]; then
    [ -f "$old_secrets/server.key" ] || { echo "$old_secrets has no server.key: not a secrets folder?" >&2; exit 1; }
    if [ -e "$STATE/secrets/server.key" ]; then
        echo "$STATE/secrets already has a server key: not copying $old_secrets over it" >&2
        exit 1
    fi
fi

echo "installing $version as $BIN_DST"
install -m 0755 "$bin" "$BIN_DST"

if ! id homesh >/dev/null 2>&1; then
    echo "adding system user homesh"
    useradd --system --no-create-home --shell /usr/sbin/nologin homesh
fi

# Serial ports' group, for a gateway over USB: dialout on Debian and Ubuntu,
# uucp on Arch.
serial_group=""
for g in dialout uucp; do
    if getent group "$g" >/dev/null; then serial_group="$g"; break; fi
done

# An existing secrets folder (server key, approved gateways and devices,
# network key backup), checked above.
if [ -n "$old_secrets" ]; then
    echo "copying $old_secrets to $STATE/secrets"
    mkdir -p "$STATE/secrets"
    cp -a "$old_secrets/." "$STATE/secrets/"
fi

args="serve --data $STATE/data --secrets $STATE/secrets"
[ -z "$listen" ] || args="$args --listen $listen"
[ -z "$usb" ] || args="$args --usb $usb"

echo "writing $UNIT"
cat > "$UNIT" <<EOF
# Written by homesh's install.sh; running it again overwrites this file.
[Unit]
Description=homesh server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=$BIN_DST $args
User=homesh
# Makes $STATE, owned by the homesh user.
StateDirectory=homesh
StateDirectoryMode=0750
${serial_group:+# For a gateway over USB.
SupplementaryGroups=$serial_group}
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
EOF

if [ -d "$STATE" ]; then
    chown -R homesh: "$STATE"
    [ ! -d "$STATE/secrets" ] || chmod -R go-rwx "$STATE/secrets"
fi

systemctl daemon-reload
systemctl enable homesh >/dev/null 2>&1
systemctl restart homesh
sleep 2
if systemctl is-active --quiet homesh; then
    echo
    echo "homesh is running. Log: journalctl -u homesh -f"
    port="${listen##*:}"
    echo "Dashboard: http://$(hostname):${port:-8081}"
else
    echo
    echo "homesh didn't start:" >&2
    journalctl -u homesh -n 20 --no-pager >&2
    exit 1
fi
