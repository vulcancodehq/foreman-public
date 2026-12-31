#!/bin/sh
# Stands for foreman, sudo, hc or herdr, by the name of its link. Records every call in the
# pipe `calls` and keeps its state beside the link.
dir=$(dirname "$0")
name=$(basename "$0")
# The pane that ends with its program.
pane=
# Opens the pipe for both directions, so that a call never waits for a reader.
note() { echo "$*" 1<>"$dir/calls"; }

fail() {
  echo "{\"error\":{\"kind\":\"$1\",\"code\":\"$1\",\"message\":\"$1\"}}" >&2
  exit 3
}

# Runs a follower as a terminal does, and records its end.
follow() {
  screen=$1
  state=$2
  shift 2
  (
    sh -c 'echo $$ >"$0"; exec "$@"' "$state.pid" "$@" 1<>"$dir/$screen" 2>/dev/null </dev/null
    code=$?
    echo finished >"$state"
    [ -z "$pane" ] || rm "$dir/panes/$pane"
    note "$screen exit $code"
  ) >/dev/null 2>&1 &
}

terminal() {
  [ -f "$dir/terminals/$1.labels" ] || fail not_found
  labels=$(sed 's/\([^=]*\)=\(.*\)/"\1":"\2"/' "$dir/terminals/$1.labels" | paste -s -d , -)
  facts=$(cat "$dir/terminals/$1.facts" 2>/dev/null)
  echo "{\"address\":\"$1\",\"state\":\"$(cat "$dir/terminals/$1.state")\",\"labels\":{$labels}$facts}"
}

hc_run() {
  given=
  parent=
  labels=
  while [ "$1" != -- ]; do
    case $1 in
      --parent)
        [ ! -f "$dir/lost_parents" ] || ! grep -qxF -- "$2" "$dir/lost_parents" || fail not_found
        parent=$2
        ;;
      --name) given=$2 ;;
      --label) labels="$labels$2
" ;;
    esac
    shift
  done
  shift
  [ -z "$given" ] || ! grep -qx -e "$given" -e "[*]" "$dir/names_taken" 2>/dev/null || fail name_taken
  number=$(($(cat "$dir/last_terminal") + 1))
  echo "$number" >"$dir/last_terminal"
  address=t$number
  printf %s "$labels" >"$dir/terminals/$address.labels"
  [ -z "$parent" ] || printf %s ",\"parent\":\"$parent\"" >"$dir/terminals/$address.facts"
  echo live >"$dir/terminals/$address.state"
  [ -f "$dir/no_follower" ] || follow hc.screen "$dir/terminals/$address.state" "$@"
  echo "{\"address\":\"$address\"}"
}

refuse_end() {
  [ -f "$dir/refuse_$1" ] || return 0
  code=$(cat "$dir/refuse_$1")
  [ "$code" != not_found ] || rm "$dir/terminals/$2.labels" "$dir/terminals/$2.state"
  fail "$code"
}

hc_ls() {
  rows=
  [ ! -f "$dir/remote_rows" ] || rows=",$(cat "$dir/remote_rows")"
  for file in "$dir"/terminals/*.labels; do
    [ -f "$file" ] || continue
    matches=1
    for label; do
      case $label in
        *=*) grep -qxF -- "$label" "$file" || matches= ;;
      esac
    done
    [ -z "$matches" ] || rows="$rows,{\"address\":\"$(basename "$file" .labels)\"}"
  done
  echo "{\"terminals\":[${rows#,}]}"
}

herdr_pane() {
  [ -f "$dir/panes/$2" ] || fail pane_not_found
  echo "{\"result\":{\"$1\":{\"pane_id\":\"$2\",\"terminal_id\":\"$(cat "$dir/herdr_terminal")\"}}}"
}

herdr_new_pane() {
  # Opens a pane and then answers as the test says.
  [ ! -f "$dir/herdr_answer" ] || . "$dir/herdr_answer"
  number=$(($(cat "$dir/last_pane") + 1))
  echo "$number" >"$dir/last_pane"
  : >"$dir/panes/w1:p$number"
  herdr_pane "$1" "w1:p$number"
}

transcript() {
  cat "$dir/log.jsonl"
  exec tail -f /dev/null
}

observe() {
  request=$(cat)
  note "sudo $* $request"
  case $request in
    *foreman-status*) cat "$dir/status.json" ;;
    *foreman-lanes*) cat "$dir/lanes.json" ;;
    *foreman-events*) exec cat "$dir/feed" ;;
    *coord-health*) cat "$dir/health.json" ;;
    *foreman-sidecars*) cat "$dir/sidecars.json" ;;
    *foreman-log-qa*) cat "$dir/qa_log.json" ;;
    *foreman-log-lane* | *foreman-log-review*)
      echo "vps-observe: transcript_disabled: the policy does not grant this transcript" >&2
      exit 2
      ;;
  esac
}

# The real parser takes the pane first and needs a direction for a split.
case "$name $1 $2 $3" in
  "herdr pane report-"*" -"* | "herdr pane release-agent -"*) exit 2 ;;
  "herdr pane split "*) case "$*" in *"--direction "*) ;; *) exit 2 ;; esac ;;
esac

case "$name $1 $2" in
  "sudo "*) observe "$@" ;;
  "foreman status "*) cat "$dir/status.json" ;;
  "foreman lanes "*) cat "$dir/lanes.json" ;;
  "foreman events "*)
    note "$name $*"
    exec cat "$dir/feed"
    ;;
  "foreman logs "*)
    note "$name $*"
    transcript
    ;;
  "hc run "*)
    note "$name $*"
    shift
    hc_run "$@"
    ;;
  "hc ls "*)
    [ ! -f "$dir/note_ls" ] || note "$name $*"
    hc_ls "$@"
    ;;
  "hc get "*/*)
    note "$name $*"
    [ ! -f "$dir/unreachable" ] || fail unavailable
    terminal "$2"
    ;;
  "hc get "*) terminal "$2" ;;
  "hc kill "*)
    note "$name $*"
    refuse_end kill "$2"
    echo finished >"$dir/terminals/$2.state"
    ;;
  "hc rm "*)
    note "$name $*"
    refuse_end rm "$2"
    rm "$dir/terminals/$2.labels" "$dir/terminals/$2.state"
    ;;
  "herdr pane get") herdr_pane pane "$3" ;;
  "herdr pane split")
    note "$name $*"
    herdr_new_pane pane
    ;;
  "herdr tab create")
    note "$name $*"
    herdr_new_pane root_pane
    ;;
  "herdr pane run")
    note "$name $*"
    [ "$4" != exec ] || pane=$3
    shift 3
    [ -z "$pane" ] || shift
    follow herdr.screen "$dir/herdr.state" "$@"
    ;;
  "herdr pane release-agent")
    note "$name $*"
    [ ! -p "$dir/gate" ] || read -r _ <"$dir/gate"
    ;;
  "herdr pane close") : >"$dir/pane_closed" ;;
  "herdr "*) note "$name $*" ;;
esac
