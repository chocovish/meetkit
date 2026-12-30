#!/usr/bin/env bash
# Measures what a call and its recording cost, and then making the video from it. Needs Docker and the images from deploy/Dockerfile:
#   docker build -f deploy/Dockerfile -t meetkit:dev .
#   docker build -f deploy/Dockerfile --target load -t meetkit-load:dev .
#
#   bench/run.sh NAME CAMERAS VIEWERS 'RECORDING OPTIONS AS JSON, or none' [SECONDS]
set -euo pipefail
export MSYS_NO_PATHCONV=1
name=$1 cameras=$2 viewers=$3 options=$4 secs=${5:-25}
id=mkbench-$name-$$
secret=benchmark-secret-of-enough-length-000
trap 'docker rm -f $id $id-load >/dev/null 2>&1; docker network rm $id >/dev/null 2>&1' EXIT

docker network create "$id" >/dev/null
docker run -d --name "$id" --network "$id" -e MEETKIT_KEYS="key:$secret" -p 127.0.0.1::7880 \
  meetkit:dev >/dev/null
config='{}'
[ "$options" != none ] && config="{\"autoRecord\":{\"minParticipants\":$cameras,\"options\":$options}}"
port=$(docker port "$id" 7880 | head -1 | sed 's/.*://')
token=$(node -e '
  const c = require("crypto"), b = (o) => Buffer.from(JSON.stringify(o)).toString("base64url");
  const t = b({ alg: "HS256", typ: "JWT" }) + "." + b({ iss: "key", sub: "", exp: Date.now() / 1000 + 600 | 0,
    grants: { roomCreate: true, roomRecord: true, roomList: true } });
  console.log(t + "." + c.createHmac("sha256", process.argv[1]).update(t).digest("base64url"))' "$secret")
until curl -sf "http://127.0.0.1:$port/healthz" >/dev/null; do sleep 0.2; done
curl -sf "http://127.0.0.1:$port/v1/rooms" -H "authorization: Bearer $token" \
  -H 'content-type: application/json' -d "{\"name\":\"load\",\"config\":$config}" >/dev/null
docker run -d --name "$id-load" --network "$id" meetkit-load:dev \
  "ws://$id:7880" key "$secret" --cameras "$cameras" --viewers "$viewers" --secs $((secs + 15)) >/dev/null
until docker logs "$id-load" 2>&1 | grep -q 'people are in'; do sleep 0.3; done
sleep 6

cpu() { docker exec "$id" sh -c 'head -1 /sys/fs/cgroup/cpu.stat' | awk '{print $2}'; }
a=$(cpu); t0=$(date +%s%N)
sleep "$secs"
b=$(cpu); t1=$(date +%s%N)
mem=$(docker exec "$id" sh -c 'grep "^anon " /sys/fs/cgroup/memory.stat' | awk '{print $2}')
awk -v n="$name" -v u=$((b - a)) -v t=$((t1 - t0)) -v m="$mem" \
  'BEGIN { printf "%-22s %6.2f CPU cores  %5.0f MB memory\n", n, u * 1000 / t, m / 1048576 }'
if [ "$options" != none ]; then
  api() { curl -sf "http://127.0.0.1:$port/v1/$1" -H "authorization: Bearer $token" "${@:2}"; }
  field() { node -e 'let s = ""; process.stdin.on("data", (d) => (s += d)).on("end", () => {
    const r = [JSON.parse(s)].flat()[0]; console.log(r[process.argv[1]] ?? "") })' "$1"; }
  recording=$(api rooms/load/recordings | field id)
  docker rm -f "$id-load" >/dev/null
  a=$(cpu); t0=$(date +%s%N); mem=0
  api rooms/load -X DELETE
  until r=$(api "recordings/$recording"); [[ $r =~ \"status\":\"(complete|failed)\" ]]; do
    now=$(docker exec "$id" sh -c 'grep "^anon " /sys/fs/cgroup/memory.stat' | awk '{print $2}')
    ((now > mem)) && mem=$now
    sleep 0.1
  done
  b=$(cpu); t1=$(date +%s%N)
  awk -v u=$((b - a)) -v t=$((t1 - t0)) -v m="$mem" -v d="$(field durationMs <<<"$r")" -v s="${BASH_REMATCH[1]}" \
    'BEGIN { printf "  the video: %s, %.0f s made in %.1f s, so %.1f times real time, with %.2f CPU cores and %.0f MB\n",
      s, d / 1000, t / 1e9, d * 1e6 / t, u * 1000 / t, m / 1048576 }'
  docker logs "$id" 2>&1 | grep -E 'WARN|ERROR|left out' | sed 's/\x1b\[[0-9;]*m//g' || true
  if [ -n "${KEEP:-}" ]; then docker cp "$id:/recordings/." "$KEEP" >/dev/null; fi
fi
