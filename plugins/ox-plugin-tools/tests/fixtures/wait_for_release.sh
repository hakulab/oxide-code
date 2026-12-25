#!/bin/sh
# Emit optional pre/post output, touch an optional ready file, and wait until a release file exists.

set -eu

before_stdout=""
before_stderr=""
before_file=""
ready_file=""
after_stdout=""
after_stderr=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --before-stdout)
      [ "$#" -ge 2 ] || exit 2
      before_stdout="$2"
      shift 2
      ;;
    --before-stderr)
      [ "$#" -ge 2 ] || exit 2
      before_stderr="$2"
      shift 2
      ;;
    --before-file)
      [ "$#" -ge 2 ] || exit 2
      before_file="$2"
      shift 2
      ;;
    --ready)
      [ "$#" -ge 2 ] || exit 2
      ready_file="$2"
      shift 2
      ;;
    --after-stdout)
      [ "$#" -ge 2 ] || exit 2
      after_stdout="$2"
      shift 2
      ;;
    --after-stderr)
      [ "$#" -ge 2 ] || exit 2
      after_stderr="$2"
      shift 2
      ;;
    --)
      shift
      break
      ;;
    -*)
      printf 'unknown option: %s\n' "$1" >&2
      exit 2
      ;;
    *)
      break
      ;;
  esac
done

[ "$#" -eq 1 ] || exit 2
release_file="$1"

if [ -n "$before_file" ]; then
  cat "$before_file"
fi
if [ -n "$before_stdout" ]; then
  printf '%s\n' "$before_stdout"
fi
if [ -n "$before_stderr" ]; then
  printf '%s\n' "$before_stderr" >&2
fi
if [ -n "$ready_file" ]; then
  touch "$ready_file"
fi

until [ -f "$release_file" ]; do
  sleep 0.02
done

if [ -n "$after_stdout" ]; then
  printf '%s\n' "$after_stdout"
fi
if [ -n "$after_stderr" ]; then
  printf '%s\n' "$after_stderr" >&2
fi
