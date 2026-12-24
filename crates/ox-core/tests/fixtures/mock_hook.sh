#!/bin/sh
# Record hook inputs and simulate responses and failures.

set -eu

[ "$#" -gt 0 ] || exit 2
mode="$1"
shift
case "$mode" in
  capture | log)
    [ "$#" -ge 1 ] || exit 2
    path="$1"
    shift
    if [ "$mode" = log ]; then
      [ "$#" -ge 1 ] || exit 2
      message="$1"
      shift
    fi
    [ "$#" -eq 0 ] || { [ "$#" -eq 2 ] && [ "$1" = --reply ]; } || exit 2

    if [ "$mode" = log ]; then
      printf '%s\n' "$message" >>"$path"
    else
      cat >"$path"
    fi
    if [ "$#" -eq 2 ]; then
      printf '%s\n' "$2"
    fi
    ;;
  append)
    [ "$#" -eq 1 ] || exit 2
    {
      cat
      printf '\n'
    } >>"$1"
    ;;
  count-start)
    [ "$#" -eq 1 ] || exit 2
    count=0
    if [ -f "$1" ]; then
      read -r count <"$1"
    fi
    count=$((count + 1))
    printf '%s\n' "$count" >"$1"
    printf '{"systemMessage":"START_%s"}\n' "$count"
    ;;
  require-file)
    [ "$#" -eq 1 ] && [ -f "$1" ] || exit 2
    ;;
  fail)
    [ "$#" -eq 1 ] || exit 2
    printf '%s\n' "$1" >&2
    exit 1
    ;;
  block)
    case "$#" in
      0) ;;
      2)
        case "$1" in
          --stderr) printf '%s\n' "$2" >&2 ;;
          --stdout) printf '%s\n' "$2" ;;
          *) exit 2 ;;
        esac
        ;;
      *) exit 2 ;;
    esac
    exit 2
    ;;
  *)
    printf 'unknown hook mode: %s\n' "$mode" >&2
    exit 2
    ;;
esac
