#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --out) out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -z "$out" ]; then
  echo "error: --out FILE is required (usage: mkreport.sh --out FILE)" >&2
  exit 1
fi
printf "report: OK\n" > "$out"
