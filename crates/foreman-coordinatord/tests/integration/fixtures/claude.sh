#!/bin/sh
input=$(cat)
case "$input" in
*hang-forever*)
  (read -r _ <../gate) &
  wait
  ;;
esac
head=$(git rev-parse HEAD) || exit 3
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"s1","structured_output":{"draft_markdown":"%s|%s|%s|%s"}}' "$head" "$HOME" "${GITHUB_TOKEN:-none}" "$(cat file.txt)"
