#!/bin/sh
# Checks the Nautilus extension's socket client and the Folio plugin
# against a real Vinkje service that syncs with the mock server.
# Run from the repository root after `cargo build`.
set -eu

bin="${CARGO_TARGET_DIR:-target}/${PROFILE:-debug}"
work="$(mktemp -d)"
trap 'kill $mock $daemon 2>/dev/null || true; rm -rf "$work"' EXIT

"$bin/vinkje-mock" > "$work/mock.out" &
mock=$!
for _ in $(seq 50); do [ -s "$work/mock.out" ] && break; sleep 0.1; done
server="$(head -n1 "$work/mock.out")"

export VINKJE_HOME="$work/home" VINKJE_SOCKET="$work/home/v.sock" VINKJE_DEV_SERVER="$server"
export HOME="$work/home" XDG_DATA_HOME="$work/home/data"
mkdir -p "$VINKJE_HOME"
printf '[settings]\ntoken_store = "file"\npoll_seconds = 5\n' > "$VINKJE_HOME/config.toml"
"$bin/vinkjed" 2> "$work/daemon.log" &
daemon=$!
for _ in $(seq 50); do [ -S "$VINKJE_SOCKET" ] && break; sleep 0.1; done

"$bin/vinkje" account add nextcloud --server "$server/nc" --user beer --app-password app-pass --folder "$work/Sync" --mode folder
for _ in $(seq 100); do [ -f "$work/Sync/Documents/notes.txt" ] && break; sleep 0.1; done
for _ in $(seq 100); do "$bin/vinkje" status | grep -q "up to date" && break; sleep 0.1; done

python3 platform/linux/nautilus/test_protocol.py "$work/Sync/Documents/notes.txt"

PATH="$(cd "$bin" && pwd):$PATH"
export PATH
vinkje folio install
plugin="$XDG_DATA_HOME/folio/plugins/vinkje"
python3 - "$plugin" "$work/Sync" <<'PY'
import json, os, stat, subprocess, sys
plugin, root = sys.argv[1], os.path.realpath(sys.argv[2])
manifest = json.load(open(os.path.join(plugin, "manifest.json")))
assert manifest["folio"] == 1
# Folio skips a plugin that a group or others may write to.
for p in (plugin, os.path.join(plugin, "manifest.json")):
    assert not os.stat(p).st_mode & (stat.S_IWGRP | stat.S_IWOTH), p
run = lambda cmd, *args: json.loads(subprocess.run(cmd + list(args), cwd=plugin, check=True, capture_output=True, text=True, timeout=10).stdout)
poll = run(manifest["poll"]["command"])
assert poll["places"][0]["path"] == root, poll
details = run(manifest["details"]["command"], os.path.join(root, "Documents/notes.txt"))
assert details == [["Vinkje", "up to date"]], details
link = run(manifest["actions"][0]["command"], os.path.join(root, "Welcome.txt"))
assert link["copy"].startswith("http"), link
print("folio ok")
PY
"$bin/vinkje" service stop
