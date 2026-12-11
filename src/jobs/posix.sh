# Runs on the computer that holds the job, read by `sh` from standard input
# after the variables `id`, `action`, `command`, `cwd`, `out` and `lines`.
# Everything is in a function called on the last line, so a connection that
# drops while sending this runs none of it.

fail() {
  echo "$1" >&2
  exit 3
}

# Makes the path in $1 absolute, starting at $2.
absolute() {
  case $1 in
    '~') printf %s "$HOME" ;;
    '~/'*) printf %s "$HOME/${1#??}" ;;
    /*) printf %s "$1" ;;
    *) printf %s "$2/$1" ;;
  esac
}

# The runner has the job's ID in its arguments, so a process that was given
# the same number after a restart isn't mistaken for it.
alive() {
  pid=$(cat "$dir/pid" 2>/dev/null) && [ -n "$pid" ] || return 1
  case $(ps -ww -o args= -p "$pid" 2>/dev/null) in
    *"$id"*) return 0 ;;
  esac
  return 1
}

pause() {
  sleep 0.2 2>/dev/null || sleep 1
}

report() {
  if alive; then
    state=running
  else
    # The runner can end between the two looks.
    state=lost
    [ -f "$dir/stop" ] && state=stopped
    [ "$state" = lost ] && [ -f "$dir/exit" ] && state=finished
  fi
  echo "state=$state"
  echo "dir=$dir"
  echo "out=$(cat "$dir/out-path")"
  echo "started=$(cat "$dir/started")"
  if [ "$state" != running ] && [ -f "$dir/exit" ]; then
    read -r code ended <"$dir/exit"
    echo "exit_code=$code"
    echo "ended=$ended"
  fi
  if [ -f "$dir/output.log" ]; then
    echo "log_bytes=$(($(wc -c <"$dir/output.log")))"
  fi
}

runner='
dir=$1
echo $$ >"$dir/pid"
# Caught, not ignored, so the command still gets the signal and this records
# how it ended.
trap : TERM
"${SHELL:-/bin/sh}" -c "$(cat "$dir/command")" </dev/null >"$dir/output.log" 2>&1
code=$?
echo "$code $(date +%s)" >"$dir/exit.tmp" && mv "$dir/exit.tmp" "$dir/exit"
'

start() {
  cwd=$(absolute "${cwd:-~}" "$HOME")
  [ -d "$cwd" ] || fail "there is no folder $cwd"
  mkdir -p "$dir" || fail "could not create $dir"
  if [ -n "$out" ]; then
    out=$(absolute "$out" "$cwd")
  else
    out=$dir/out
  fi
  mkdir -p "$out" || fail "could not create $out"
  cd "$cwd" || fail "could not open $cwd"
  printf '%s\n' "$command" >"$dir/command"
  printf '%s\n' "$out" >"$dir/out-path"
  date +%s >"$dir/started"
  CL_JOB_ID=$id CL_JOB_OUT=$out
  export CL_JOB_ID CL_JOB_OUT
  # A process group of its own, so `stop` reaches everything it starts.
  if command -v setsid >/dev/null 2>&1; then
    umask "$mask"
    nohup setsid sh -c "$runner" computer-link-job "$dir" </dev/null >/dev/null 2>&1 &
  else
    # macOS has no setsid. Job control gives background jobs their own group.
    set -m
    umask "$mask"
    nohup sh -c "$runner" computer-link-job "$dir" </dev/null >/dev/null 2>&1 &
  fi
  tries=0
  while [ ! -s "$dir/pid" ] && [ $tries -lt 25 ]; do
    pause
    tries=$((tries + 1))
  done
  [ -s "$dir/pid" ] || fail "the job did not start"
  report
}

stop() {
  if alive; then
    : >"$dir/stop"
    kill -s TERM -- "-$pid" 2>/dev/null
    tries=0
    while alive && [ $tries -lt 50 ]; do
      pause
      tries=$((tries + 1))
    done
    # Whatever ignored that.
    kill -s KILL -- "-$pid" 2>/dev/null
    [ -f "$dir/exit" ] || echo "137 $(date +%s)" >"$dir/exit"
  fi
  report
}

main() {
  mask=$(umask)
  umask 077
  case $(uname -s) in
    Darwin) dir="$HOME/Library/Application Support/computer-link/jobs/$id" ;;
    *) dir="${XDG_DATA_HOME:-$HOME/.local/share}/computer-link/jobs/$id" ;;
  esac
  [ "$action" = start ] || [ -f "$dir/started" ] || fail "there is no job $id on this computer"
  case $action in
    start) start ;;
    status) report ;;
    stop) stop ;;
    logs)
      [ -f "$dir/output.log" ] || return 0
      if [ -n "$lines" ]; then
        tail -n "$lines" "$dir/output.log"
      else
        cat "$dir/output.log"
      fi
      ;;
  esac
}
main
