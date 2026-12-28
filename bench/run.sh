#!/usr/bin/env bash
# Measures what a call and its recording cost. Needs Docker and the images from deploy/Dockerfile:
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
  docker logs "$id" 2>&1 | grep -E 'WARN|ERROR' || true
  docker stop -t 20 "$id" >/dev/null
  docker logs "$id" 2>&1 | grep -E 'left out|recording ended' | sed 's/\x1b\[[0-9;]*m//g' || true
  if [ -n "${KEEP:-}" ]; then docker cp "$id:/recordings/." "$KEEP" >/dev/null; fi
fi
