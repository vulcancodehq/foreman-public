#!/bin/sh
refusal="$(dirname "$0")/refuse-kill"
case "$*" in
*" /bin/kill "*)
  if [ -e "$refusal" ]; then
    rm "$refusal"
    exit 1
  fi
  ;;
esac
while [ "$1" != "--" ]; do shift; done
shift
exec "$@"
