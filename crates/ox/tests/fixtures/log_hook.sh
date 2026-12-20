#!/bin/sh
# Append one session hook payload per line.

set -eu

[ "$#" -eq 1 ] || exit 2
{
  cat
  printf '\n'
} >>"$1"
