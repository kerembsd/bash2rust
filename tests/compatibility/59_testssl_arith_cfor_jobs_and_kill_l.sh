#!/usr/bin/env bash
set -u

# 1. C-style for ((;;)) loop with continue running the step expression
odd_list=""
for (( i=0; i < 7; i++ )); do
    if (( i % 2 == 0 )); then
        continue
    fi
    odd_list+="${i},"
    if (( i == 5 )); then
        break
    fi
done
echo "odd=$odd_list:i=$i"

# 2. kill -l in a pipeline and signal lookup by number
kill -l | grep -q 'KILL' && echo "kill_l_pipe=has_kill"
kill -l 9 | tr 'a-z' 'A-Z'

# 3. Background jobs (&) and wait with exit codes
( printf 'job_a\n' > ./job_a.txt; exit 0 ) &
pid_a=$!
( printf 'job_b\n' > ./job_b.txt; exit 7 ) &
pid_b=$!
wait "$pid_a"
rc_a=$?
wait "$pid_b"
rc_b=$?
echo "jobs=$(cat ./job_a.txt):$(cat ./job_b.txt):rc=$rc_a,$rc_b"

# 4. Declaration builtin preserves unsplit $IFS (`local old_ifs=$IFS`)
preserve_ifs() {
    local old_ifs=$IFS dummy_a dummy_b
    IFS=':'
    local parts="1 2 3"
    IFS=$old_ifs
    local joined=""
    for item in $parts; do
        joined+="${item}-"
    done
    echo "ifs=${joined}:${#old_ifs}"
}
preserve_ifs

