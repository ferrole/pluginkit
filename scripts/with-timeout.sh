#!/bin/bash
# 带超时运行一条命令：到点结束它的整个进程组，退出码 124。
# 用法: scripts/with-timeout.sh <秒数> <命令> [参数...]
set -u

seconds=$1
shift

if command -v timeout >/dev/null 2>&1; then
  exec timeout --kill-after=5 "$seconds" "$@"
fi

# macOS 没有自带 timeout：让命令自成进程组，另起一个看门狗到点整组结束。
perl -e 'setpgrp(0, 0); exec @ARGV or die "cannot exec $ARGV[0]: $!"' "$@" &
pid=$!
trap 'kill -TERM -- "-$pid" 2>/dev/null' INT TERM
(
  sleep "$seconds"
  kill -TERM -- "-$pid" 2>/dev/null
  sleep 5
  kill -KILL -- "-$pid" 2>/dev/null
) &
watchdog=$!
wait "$pid"
code=$?
kill "$watchdog" 2>/dev/null
wait "$watchdog" 2>/dev/null
if [ "$code" -eq 143 ] || [ "$code" -eq 137 ]; then
  echo "with-timeout: 超过 ${seconds} 秒，已终止: $*" >&2
  exit 124
fi
exit "$code"
