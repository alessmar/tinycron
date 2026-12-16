#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# End-to-end smoke test of a built tinycron image:  tests/smoke.sh <image> [port]
# Needs docker, curl and jq. Its tasks run scripts it uploads, so it needs no outbound network.
set -euo pipefail

IMAGE=${1:?usage: tests/smoke.sh <image> [port]}
PORT=${2:-18088}
NAME=tinycron-smoke-$$
URL=http://127.0.0.1:$PORT
H='X-Requested-With: tinycron'
fails=0

cleanup() {
    local rc=$?
    if [ "$rc" -ne 0 ]; then # whatever went wrong, show what the server said
        echo "--- container state: $(docker inspect -f '{{.State.Status}} exit={{.State.ExitCode}} oom={{.State.OOMKilled}}' "$NAME" 2>&1)"
        echo "--- container log (last 40 lines):"
        docker logs "$NAME" 2>&1 | tail -40
    fi
    docker rm -f "$NAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

ok()  { printf '  ok   %s\n' "$1"; }
bad() { printf '  FAIL %s\n' "$1"; fails=$((fails + 1)); }
expect() { # expect "description" "actual" "expected"
    if [ "$2" = "$3" ]; then ok "$1"; else bad "$1 (got '$2', wanted '$3')"; fi
}
api() { curl -fsS -m 10 -H "$H" "$@"; }
new_task() { # name command [timeout_s] -> task id
    api --data-urlencode "name=$1" -d "cron=0 0 1 1 *&timeout_s=${3:-20}&enabled=0" --data-urlencode "command=$2" "$URL/api/tasks" | jq -r .id
}
run_task() { api -X POST -d '' "$URL/api/tasks/$1/run" | jq -r .run_id; }
wait_run() { # run id -> prints the final status
    local s i
    for i in $(seq 1 60); do
        s=$(api "$URL/api/runs/$1" | jq -r .status)
        case $s in queued | running) sleep 0.5 ;; *) echo "$s"; return ;; esac
    done
    echo "$s"
}

echo "image: $IMAGE ($(docker image inspect "$IMAGE" --format '{{.Size}}' | awk '{printf "%.1f MB", $1 / 1e6}'))"
docker run -d --name "$NAME" -p "127.0.0.1:$PORT:7172" "$IMAGE" >/dev/null

echo "start"
for _ in $(seq 1 40); do curl -fsS -o /dev/null "$URL/" 2>/dev/null && break || sleep 0.5; done
expect "UI is served" "$(curl -s -o /dev/null -w '%{http_code}' "$URL/")" 200
expect "API refuses a request without the CSRF header" "$(curl -s -o /dev/null -w '%{http_code}' "$URL/api/tasks")" 401
plugins=$(api "$URL/api/plugins")
expect "bundled plugin is listed" "$(echo "$plugins" | jq -r '.available | index("public_ip") != null')" true || true
echo "$plugins" | jq -e '.available | index("public_ip") != null' >/dev/null || echo "  /api/plugins answered: $plugins"

up() { curl -s -o /dev/null -w '%{http_code}' -H "$H" -H 'Content-Type: application/octet-stream' -X POST --data-binary @"$1" "$URL/api/plugins/$2"; }
work=$(mktemp -d)

echo "tasks and runs"
cat > "$work/w.js" <<'JS'
export function main(args) { print("hello " + args[0]); }
export function fail() { print("oops"); return 3; }
export function spin() { for (;;) {} }
JS
expect "the test script is uploaded" "$(up "$work/w.js" smokework)" 200
id=$(new_task "hello" '@smokework one')
r1=$(run_task "$id")
expect "a task succeeds" "$(wait_run "$r1")" ok
expect "output is captured" "$(api "$URL/api/runs/$r1" | jq -r .output)" "hello one"
expect "the executed command is recorded" "$(api "$URL/api/runs/$r1" | jq -r .command)" '@smokework one'
api --data-urlencode "name=hello" -d 'cron=0 0 1 1 *&timeout_s=20&enabled=0' --data-urlencode 'command=@smokework two' "$URL/api/tasks/$id/update" >/dev/null
r2=$(run_task "$id")
wait_run "$r2" >/dev/null
expect "a later run records the new command" "$(api "$URL/api/runs/$r2" | jq -r .command)" '@smokework two'
expect "an earlier run keeps its original command" "$(api "$URL/api/runs/$r1" | jq -r .command)" '@smokework one'
rf=$(run_task "$(new_task "failing" '@smokework:fail')")
expect "a failing run is reported as failed" "$(wait_run "$rf")" failed
expect "its exit code is kept" "$(api "$URL/api/runs/$rf" | jq -r .exit_code)" 3
expect "a shell command is refused" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=* * * * *' --data-urlencode 'command=echo hi' "$URL/api/tasks")" 400

echo "script plugins"
cat > "$work/s.js" <<'JS'
export function main(args) { print("hello " + args.length); }
export function seven() { return 7; }
export function boom() { throw new Error("boom"); }
export function spin() { for (;;) {} }
function helper() {}
JS
expect "a script is uploaded" "$(up "$work/s.js" smokescript)" 200
expect "it is listed and removable" "$(api "$URL/api/plugins" | jq -r '(.available | index("smokescript") != null) and (.removable | index("smokescript") != null)')" true
rs1=$(run_task "$(new_task "script" '@smokescript a b')")
expect "a script function runs with its arguments" "$(wait_run "$rs1"):$(api "$URL/api/runs/$rs1" | jq -r .output)" "ok:hello 2"
rs2=$(run_task "$(new_task "script exit" '@smokescript:seven')")
expect "its return value is the exit code" "$(wait_run "$rs2"):$(api "$URL/api/runs/$rs2" | jq -r .exit_code)" failed:7
rs3=$(run_task "$(new_task "script throw" '@smokescript:boom')")
expect "a throw fails the run with its message" "$(wait_run "$rs3"):$(api "$URL/api/runs/$rs3" | jq -r '.output | contains("boom")')" failed:true
rs4=$(run_task "$(new_task "script loop" '@smokescript:spin' 2)")
expect "a script over its timeout is stopped" "$(wait_run "$rs4")" timeout
expect "a function the script does not export is rejected when saving" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=* * * * *' --data-urlencode 'command=@smokescript:helper' "$URL/api/tasks")" 400
expect "the exported functions are listed" "$(api "$URL/api/plugins" | jq -c '.functions.smokescript')" '["boom","main","seven","spin"]'
expect "a missing script function is rejected when saving" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=* * * * *' --data-urlencode 'command=@smokescript:nofn' "$URL/api/tasks")" 400
expect "removing the script works" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/plugins/smokescript/delete")" 200

echo "plugin upload checks"
expect "an uploaded script is listed and removable" "$(up "$work/s.js" smokescript >/dev/null; api "$URL/api/plugins" | jq -r '(.available | index("smokescript") != null) and (.removable | index("smokescript") != null)')" true
printf 'export function main( {\n' > "$work/bad.js"
expect "a script that does not compile is refused" "$(up "$work/bad.js" broken)" 400
printf '\177ELF\002\001\001\000\377\376' > "$work/bin.so"
expect "a binary file is refused" "$(up "$work/bin.so" binary)" 400
expect "a shipped plugin cannot be replaced" "$(up "$work/s.js" public_ip)" 400
expect "a bad name is refused" "$(up "$work/s.js" 'bad.name')" 400
expect "removing it again works" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/plugins/smokescript/delete")" 200
expect "it is gone from the list" "$(api "$URL/api/plugins" | jq -r '.available | index("smokescript") == null')" true
expect "a shipped plugin cannot be removed" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/plugins/public_ip/delete")" 404
rm -f "$work/s.js" "$work/bad.js" "$work/bin.so"

echo "validation"
expect "a bad cron expression is rejected" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=not a cron' --data-urlencode 'command=@smokework' "$URL/api/tasks")" 400
expect "an unknown plugin is rejected" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=* * * * *' --data-urlencode 'command=@nosuchplugin' "$URL/api/tasks")" 400
expect "a task cannot overlap itself" "$(id=$(new_task overlap '@smokework:spin' 2); run_task "$id" >/dev/null; curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/tasks/$id/run")" 400

echo "concurrency (6 tasks, 5 rounds, all started at the same instant)"
ids=()
for n in 1 2 3 4 5 6; do ids+=("$(new_task "burst$n" "@smokework task-$n")"); done
for _ in 1 2 3 4 5; do
    for t in "${ids[@]}"; do api -X POST -d '' "$URL/api/tasks/$t/run" >/dev/null & done
    wait
    sleep 0.5
done
sleep 1.5
total=0 good=0
for t in "${ids[@]}"; do
    runs=$(api "$URL/api/tasks/$t/runs")
    total=$((total + $(echo "$runs" | jq length)))
    good=$((good + $(echo "$runs" | jq '[.[] | select(.status == "ok")] | length')))
done
expect "every burst run finished ok" "$good/$total" "30/30"
expect "no run is stuck" "$(for t in "${ids[@]}"; do api "$URL/api/tasks/$t/runs" | jq '[.[] | select(.status == "queued" or .status == "running")] | length'; done | paste -sd+ | bc)" 0
expect "the server is still running" "$(docker inspect -f '{{.State.Running}}' "$NAME")" true
expect "no database or runner errors were logged" "$(docker logs "$NAME" 2>&1 | grep -ciE 'i/o|cannot save|runner process exited|segfault' || true)" 0

rm -f "$work/w.js"; rmdir "$work"

echo "shutdown"
start=$(date +%s)
docker stop "$NAME" >/dev/null
took=$(($(date +%s) - start))
[ "$took" -le 5 ] && ok "docker stop took ${took}s" || bad "docker stop took ${took}s (SIGTERM ignored?)"
expect "it exited cleanly" "$(docker inspect -f '{{.State.ExitCode}}' "$NAME")" 0

if [ "$fails" -ne 0 ]; then
    echo "$fails check(s) failed"
    exit 1
fi
echo "all checks passed"
