#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-or-later
# End-to-end smoke test of a built tinycron image:  tests/smoke.sh <image> [port]
# Needs docker, curl and jq. It only uses shell tasks, so it needs no outbound network.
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

echo "tasks and runs"
id=$(new_task "hello" 'echo hello; echo "uid=$(id -u)"')
r1=$(run_task "$id")
expect "shell task succeeds" "$(wait_run "$r1")" ok
expect "output is captured" "$(api "$URL/api/runs/$r1" | jq -r '.output | contains("hello")')" true
expect "runs as an unprivileged user" "$(api "$URL/api/runs/$r1" | jq -r '.output | contains("uid=65534")')" true
expect "the executed command is recorded" "$(api "$URL/api/runs/$r1" | jq -r .command)" 'echo hello; echo "uid=$(id -u)"'
api --data-urlencode "name=hello" -d 'cron=0 0 1 1 *&timeout_s=20&enabled=0' --data-urlencode 'command=echo changed' "$URL/api/tasks/$id/update" >/dev/null
r2=$(run_task "$id")
wait_run "$r2" >/dev/null
expect "a later run records the new command" "$(api "$URL/api/runs/$r2" | jq -r .command)" 'echo changed'
expect "an earlier run keeps its original command" "$(api "$URL/api/runs/$r1" | jq -r '.command | contains("hello")')" true
fail_id=$(new_task "failing" 'echo oops >&2; exit 3')
rf=$(run_task "$fail_id")
expect "a failing command is reported as failed" "$(wait_run "$rf")" failed
expect "its exit code is kept" "$(api "$URL/api/runs/$rf" | jq -r .exit_code)" 3
slow_id=$(new_task "slow" 'sleep 30' 2)
rs=$(run_task "$slow_id")
expect "a command over its timeout is killed" "$(wait_run "$rs")" timeout

echo "plugin upload"
work=$(mktemp -d)
if command -v gcc >/dev/null 2>&1; then
    # a plugin without any library dependency, so it loads on any libc: tc_main exits 7, tc_other exits 9
    printf 'int tc_main(int a, char **v) { (void)a; (void)v; return 7; }\nint tc_other(int a, char **v) { (void)a; (void)v; return 9; }\n' > "$work/p.c"
    gcc -shared -fPIC -nostdlib -o "$work/smoke.so" "$work/p.c"
    up() { curl -s -o /dev/null -w '%{http_code}' -H "$H" -H 'Content-Type: application/octet-stream' -X POST --data-binary @"$1" "$URL/api/plugins/$2"; }
    expect "a valid plugin is uploaded" "$(up "$work/smoke.so" smoketest)" 200
    expect "it is listed and removable" "$(api "$URL/api/plugins" | jq -r '(.available | index("smoketest") != null) and (.removable | index("smoketest") != null)')" true
    pid=$(new_task "uploaded plugin" '@smoketest')
    rp=$(run_task "$pid")
    expect "the uploaded plugin runs (its exit code comes back)" "$(wait_run "$rp"):$(api "$URL/api/runs/$rp" | jq -r .exit_code)" failed:7
    pid2=$(new_task "uploaded plugin job" '@smoketest:other')
    rp2=$(run_task "$pid2")
    expect "a second function of the same file runs (@name:job)" "$(wait_run "$rp2"):$(api "$URL/api/runs/$rp2" | jq -r .exit_code)" failed:9
    printf 'not a shared object\n' > "$work/junk.so"
    expect "a text file is refused" "$(up "$work/junk.so" junk)" 400
    expect "a shipped plugin cannot be replaced" "$(up "$work/smoke.so" public_ip)" 400
    expect "a bad name is refused" "$(up "$work/smoke.so" 'bad.name')" 400
    expect "removing the uploaded plugin works" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/plugins/smoketest/delete")" 200
    expect "it is gone from the list" "$(api "$URL/api/plugins" | jq -r '.available | index("smoketest") == null')" true
    expect "a shipped plugin cannot be removed" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/plugins/public_ip/delete")" 404
else
    echo "  skip (gcc is not installed, cannot build a test plugin)"
fi
rm -f "$work/smoke.so" "$work/p.c" "$work/junk.so"; rmdir "$work"

echo "validation"
expect "a bad cron expression is rejected" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=not a cron' --data-urlencode 'command=true' "$URL/api/tasks")" 400
expect "an unknown plugin is rejected" "$(curl -s -o /dev/null -w '%{http_code}' -H "$H" --data-urlencode 'name=x' -d 'cron=* * * * *' --data-urlencode 'command=@nosuchplugin' "$URL/api/tasks")" 400
expect "a task cannot overlap itself" "$(id=$(new_task overlap 'sleep 2'); run_task "$id" >/dev/null; curl -s -o /dev/null -w '%{http_code}' -H "$H" -X POST -d '' "$URL/api/tasks/$id/run")" 400

echo "concurrency (6 tasks, 5 rounds, all started at the same instant)"
ids=()
for n in 1 2 3 4 5 6; do ids+=("$(new_task "burst$n" "echo task-$n")"); done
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
