#!/usr/bin/env bash
# The watch: this Plugin against what Yoke last published. The newest programs are installed from the module
# proxy, the Plugin is built and taken into try/ by them as anyone's would be, run under a real Core, and asked
# its devices: by UDisks2 where it runs, by the kernel where it does not. Nothing is changed on the runner's
# disks: only questions are asked. Then the same Plugin is run with `--backend kernel`, which reads the
# runner's devices and mounts from the kernel and refuses every change as unsupported.
# Usage: watch.sh [results directory]
set -uo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
results="${1:-$root/.results}"
mkdir -p "$results" && results="$(cd "$results" && pwd)" # absolute: the script moves into try/
date -u +%Y-%m-%dT%H:%M:%SZ > "$results/started"
CASE=yoke-plugin-storage:the-watch.01

finish() { # <verdict line>...
  printf '%s\n' "$@" | tee "$results/checks.txt"
  date -u +%Y-%m-%dT%H:%M:%SZ > "$results/finished"
  ! grep -qv '^pass' "$results/checks.txt"
  exit $?
}

# Short, since the longest socket path of the instance is computed under it and bounded.
work="$(mktemp -d /tmp/w.XXX)"
trap 'kill "${running:-0}" 2>/dev/null; rm -rf "$work"' EXIT
mkdir -p "$work/bin" "$work/r" "$work/state" "$work/config/yoke"
export GOBIN="$work/bin" PATH="$work/bin:$PATH" XDG_RUNTIME_DIR="$work/r" XDG_STATE_HOME="$work/state" XDG_CONFIG_HOME="$work/config"
printf 'install_root: %s\n' "$work/apps" > "$work/config/yoke/manager.conf"

release="$(go list -m -f '{{.Version}}' github.com/yoke-project/yoke@latest)" || finish "FAIL  $CASE — the newest release of yoke cannot be read"
echo "watch: yoke $release"
echo "$release" > "$results/release"
for program in yoke yoke-compose yoke-core yoke-guardian yoke-auth; do
  go install "github.com/yoke-project/yoke/cmd/$program@$release" || finish "FAIL  $CASE — $program $release does not install"
done

cd "$root/try" || finish "FAIL  $CASE — no try/"
yoke-compose remove units.storage > /dev/null 2>&1
rm -f components/plugins/storage manifests/com.yoke.storage.yaml
said="$(yoke-compose add plugin .. --yes 2>&1)" || finish "FAIL  $CASE — the Plugin is not taken under $release: $(tail -n 2 <<<"$said" | tr '\n' ' ')"

cd "$root" || exit 1
yoke app run --from try > "$work/run.log" 2>&1 &
running=$!
for _ in $(seq 1 30); do
  grep -q 'is observable' "$work/run.log" && break
  sleep 1
done
grep -q 'is observable' "$work/run.log" || finish "FAIL  $CASE — the instance did not come up under $release: $(tail -n 3 "$work/run.log" | tr '\n' ' ')"
instance="$(sed -n '1s/ runs .*//p' "$work/run.log" | head -n 1)"

# std: yoke-plugin-storage:the-watch.01
probe() { # <instance>; says why on a failure
  yoke plugin grant com.yoke.storage query.storage.devices.answer --instance "$1" > /dev/null || { echo "the grant was refused"; return 1; }
  yoke unit restart storage --instance "$1" > /dev/null || { echo "the unit did not restart"; return 1; }
  sleep 3
  local said
  if said="$(yoke unit ask storage storage.devices --instance "$1" 2>&1)"; then
    grep -q '"sequence"' <<<"$said" || { echo "the answer holds no sequence: $said"; return 1; }
  else
    grep -q 'unavailable' <<<"$said" || { echo "the question was refused, and not for want of UDisks2: $said"; return 1; }
  fi
}

if probe "$instance" > "$work/why"; then verdict="pass  $CASE"; else verdict="FAIL  $CASE — under $release: $(cat "$work/why")"; fi
kill -INT "$running" 2>/dev/null
for _ in $(seq 1 30); do kill -0 "$running" 2>/dev/null || break; sleep 1; done

KERNEL=yoke-plugin-storage:the-watch.02
app="$work/kernel"
mkdir -p "$app"
cp -r try/yoke.yaml try/plugins.yaml try/components try/manifests "$app/"
# The same instance keeps a history, an hour read every second, which .03 asks.
sed -i 's|^    exec: components/plugins/storage$|&\n    args: ["--backend", "kernel", "--history-seconds", "3600", "--history-step-ms", "1000"]|' "$app/yoke.yaml"
# std: yoke-plugin-storage:the-watch.02
kernel() { # <instance>; says why on a failure
  for capability in query.storage.devices.answer query.storage.mounts.answer query.storage.plan.answer; do
    yoke plugin grant com.yoke.storage "$capability" --instance "$1" > /dev/null || { echo "the grant was refused"; return 1; }
  done
  yoke unit restart storage --instance "$1" > /dev/null || { echo "the unit did not restart"; return 1; }
  sleep 3
  local said
  said="$(yoke unit ask storage storage.devices --instance "$1" 2>&1)" || { echo "the devices were refused: $said"; return 1; }
  grep -q '"backend":"kernel"' <<<"$said" || { echo "the record names no kernel backend: $said"; return 1; }
  grep -q '"kind":"disk"' <<<"$said" || { echo "the record holds no disk: $said"; return 1; }
  said="$(yoke unit ask storage storage.mounts --instance "$1" 2>&1)" || { echo "the mounts were refused: $said"; return 1; }
  grep -q '"mountpoint":"/"' <<<"$said" || { echo "the mounts hold no root: $said"; return 1; }
  said="$(echo '{"action":"format","device":"/dev/sda1","fstype":"ext4"}' | yoke unit ask storage storage.plan --input - --instance "$1" 2>&1)" && { echo "a format was planned: $said"; return 1; }
  grep -q 'unsupported' <<<"$said" || { echo "a format's plan was refused, but not as unsupported: $said"; return 1; }
}
HISTORY=yoke-plugin-storage:the-watch.03
# std: yoke-plugin-storage:the-watch.03
history() { # <instance>; says why on a failure
  yoke plugin grant com.yoke.storage query.storage.history.answer --instance "$1" > /dev/null || { echo "the grant was refused"; return 1; }
  yoke unit restart storage --instance "$1" > /dev/null || { echo "the unit did not restart"; return 1; }
  sleep 5
  local said
  said="$(yoke unit ask storage storage.history --instance "$1" 2>&1)" || { echo "the history was refused: $said"; return 1; }
  grep -q '"stream":"storage.io"' <<<"$said" || { echo "the answer is not the I/O's: $said"; return 1; }
  grep -Eq '"sequence":[1-9]' <<<"$said" || { echo "the answer counts no reading: $said"; return 1; }
  grep -q '"step_ms":1000' <<<"$said" || { echo "the answer is not at the step asked: $said"; return 1; }
  grep -Eq '"name":"[a-z0-9]+\.read_bps"' <<<"$said" || { echo "the answer holds no disk's reads: $said"; return 1; }
  ! grep -Eq '"name":"(sd[a-z]+[0-9]+|vd[a-z]+[0-9]+|nvme[0-9]+n[0-9]+p[0-9]+|mmcblk[0-9]+p[0-9]+)\.' <<<"$said" || { echo "a partition keeps a history: $said"; return 1; }
}
yoke app run --from "$app" > "$work/run2.log" 2>&1 &
running=$!
for _ in $(seq 1 30); do
  grep -q 'is observable' "$work/run2.log" && break
  sleep 1
done
if ! grep -q 'is observable' "$work/run2.log"; then
  verdict2="FAIL  $KERNEL — the instance did not come up under $release: $(tail -n 3 "$work/run2.log" | tr '\n' ' ')"
  verdict3="FAIL  $HISTORY — the instance did not come up under $release"
else
  instance="$(sed -n '1s/ runs .*//p' "$work/run2.log" | head -n 1)"
  if kernel "$instance" > "$work/why"; then verdict2="pass  $KERNEL"; else verdict2="FAIL  $KERNEL — under $release: $(cat "$work/why")"; fi
  if history "$instance" > "$work/why"; then verdict3="pass  $HISTORY"; else verdict3="FAIL  $HISTORY — under $release: $(cat "$work/why")"; fi
  kill -INT "$running" 2>/dev/null
  for _ in $(seq 1 30); do kill -0 "$running" 2>/dev/null || break; sleep 1; done
fi
finish "$verdict" "$verdict2" "$verdict3"
