#!/usr/bin/env bash
# End-to-end check of acceptance criteria 1 and 6 from the design summary:
#   1. two devices sync a folder with external internet access blocked;
#   6. network inspection shows strict private mode contacts no public infrastructure.
#
# Runs two `synth-sync daemon` processes inside a fresh network namespace that only has a
# loopback interface (no route to the internet at all), under strace recording every
# connect/sendto/sendmsg destination. Any non-loopback destination fails the run.
#
# Usage: scripts/e2e-lan.sh [path/to/synth-sync]
set -euo pipefail

BIN="$(realpath "${1:-target/release/synth-sync}")"
if [[ -z "${SYNTH_E2E_IN_NETNS:-}" ]]; then
  command -v unshare >/dev/null || { echo "need unshare"; exit 2; }
  command -v strace >/dev/null || { echo "need strace"; exit 2; }
  export SYNTH_E2E_IN_NETNS=1
  exec unshare --net --map-root-user -- "$0" "$BIN"
fi

# --- inside the namespace ---------------------------------------------------------
python3 - <<'PY'
import fcntl, socket, struct
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
fcntl.ioctl(s, 0x8914, struct.pack("16sH14s", b"lo", 0x1 | 0x40, b"\0" * 14))  # SIOCSIFFLAGS up
PY
echo "netns interfaces: $(python3 -c 'import socket; print(" ".join(n for _, n in socket.if_nameindex()))')"
if python3 -c "import socket; socket.create_connection(('1.1.1.1', 443), timeout=2)" 2>/dev/null; then
  echo "FAIL: internet reachable inside namespace"; exit 1
fi
echo "PASS internet unreachable inside namespace"

W="${SYNTH_E2E_WORKDIR:-$(mktemp -d)}"; mkdir -p "$W"
PA=""; PB=""
cleanup() {
  kill $PA $PB 2>/dev/null || true; wait 2>/dev/null || true
  [[ -z "${SYNTH_E2E_WORKDIR:-}" ]] && rm -rf "$W"
}
trap cleanup EXIT
A="$W/a"; B="$W/b"
mkdir -p "$W/shareA" "$W/shareB"

ID_A=$("$BIN" --home "$A" init --name laptop --listen 127.0.0.1:22001 2>/dev/null)
ID_B=$("$BIN" --home "$B" init --name nas --listen 127.0.0.1:22002 2>/dev/null)
SID=$("$BIN" --home "$A" share create "$W/shareA" 2>/dev/null)
"$BIN" --home "$B" share join "$SID" "$W/shareB" 2>/dev/null
"$BIN" --home "$A" peer add "$ID_B" --addr 127.0.0.1:22002 --share "$SID" 2>/dev/null
"$BIN" --home "$B" peer add "$ID_A" --addr 127.0.0.1:22001 --share "$SID" 2>/dev/null
for h in "$A" "$B"; do
  python3 -c "import json,sys; p=sys.argv[1]+'/config.json'; c=json.load(open(p)); c['scan_interval_secs']=0.5; json.dump(c,open(p,'w'),indent=1)" "$h"
done
echo "device A=$ID_A"; echo "device B=$ID_B"; echo "share=$SID"

# Seed A with a small photo-library-like tree.
mkdir -p "$W/shareA/2026/11-28 Trip" "$W/shareA/empty"
head -c $((5*1024*1024+123)) /dev/urandom > "$W/shareA/2026/11-28 Trip/DSC_0001.NEF"
echo '<x:xmpmeta rating="3"/>' > "$W/shareA/2026/11-28 Trip/DSC_0001.xmp"
printf 'caf\xc3\xa9' > "$W/shareA/2026/Café.txt"
for i in $(seq 1 50); do echo "small $i" > "$W/shareA/2026/small-$i.txt"; done

snapshot() { (cd "$1" && find . -path ./.synth -prune -o \( -type f -o -type d \) -print | LC_ALL=C sort | while read -r f; do if [[ -f "$f" ]]; then echo "$f $(sha256sum < "$f" | cut -c1-16)"; else echo "$f/"; fi; done); }
wait_same() {
  local what="$1"
  for _ in $(seq 1 240); do
    if [[ "$(snapshot "$W/shareA")" == "$(snapshot "$W/shareB")" ]]; then echo "PASS $what"; return 0; fi
    sleep 0.25
  done
  echo "FAIL $what"; diff <(snapshot "$W/shareA") <(snapshot "$W/shareB") || true; exit 1
}

TRACE="trace=connect,sendto,sendmsg,sendmmsg,write,close"
RUST_LOG=warn strace -f -qq -e "$TRACE" -o "$W/trace.a" "$BIN" --home "$A" daemon 2>"$W/log.a" & PA=$!
RUST_LOG=warn strace -f -qq -e "$TRACE" -o "$W/trace.b" "$BIN" --home "$B" daemon 2>"$W/log.b" & PB=$!

wait_same "initial sync A -> B ($(du -sh "$W/shareA" | cut -f1))"

echo "edited on nas" >> "$W/shareB/2026/11-28 Trip/DSC_0001.xmp"
rm "$W/shareB/2026/small-7.txt"
mkdir -p "$W/shareB/from-nas" && echo hi > "$W/shareB/from-nas/note.txt"
wait_same "edits and delete B -> A"
[[ ! -e "$W/shareA/2026/small-7.txt" ]] && echo "PASS delete propagated" || { echo "FAIL delete"; exit 1; }

# Signal the daemons themselves (children of strace), then wait for clean exit.
for p in $PA $PB; do for c in $(cat /proc/$p/task/*/children 2>/dev/null); do kill -INT "$c"; done; done
for _ in $(seq 1 40); do kill -0 $PA 2>/dev/null || kill -0 $PB 2>/dev/null || break; sleep 0.25; done
if kill -0 $PA 2>/dev/null || kill -0 $PB 2>/dev/null; then echo "FAIL daemons did not exit on SIGINT"; exit 1; fi
echo "PASS daemons shut down cleanly on SIGINT"

# Negative control: the analyzer must reject a public destination and data on a probe socket.
cat > "$W/bad.trace" <<'T'
1  connect(5, {sa_family=AF_INET, sin_port=htons(443), sin_addr=inet_addr("1.1.1.1")}, 16) = 0
2  connect(6, {sa_family=AF_INET, sin_port=htons(1), sin_addr=inet_addr("10.254.254.254")}, 16) = 0
2  write(6, "x", 1)                     = 1
T
if python3 "$(dirname "$0")/analyze-strace.py" "$W/bad.trace" >/dev/null; then echo "FAIL analyzer accepted a bad trace"; exit 1; fi
echo "PASS analyzer rejects public destinations (negative control)"
echo "--- network destinations seen by strace (A and B) ---"
if ! python3 "$(dirname "$0")/analyze-strace.py" "$W"/trace.a "$W"/trace.b; then
  echo "FAIL strict private mode"; exit 1
fi
echo "PASS strict private mode: only loopback destinations (plus data-free route probes)"
"$BIN" --home "$B" status 2>/dev/null
echo "ALL PASSED"
