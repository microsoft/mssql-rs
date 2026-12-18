#!/usr/bin/env bash
# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# Reuse a pre-installed Homebrew formula (or CLI command) on hosted macOS
# runners instead of upgrading or reinstalling from source now that Homebrew
# dropped Intel macOS bottles.
#
# Usage:
#   ensure-macos-brew-pkg.sh [--command <cmd>] <formula>

set -euo pipefail

usage() {
  echo "Usage: $0 [--command <cmd>] <formula>" >&2
  exit 2
}

check_cmd=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --command)
      if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        usage
      fi
      check_cmd="$2"
      shift 2
      ;;
    -h|--help)
      usage
      ;;
    --)
      shift
      break
      ;;
    -*)
      echo "##[error]Unknown option: $1" >&2
      usage
      ;;
    *)
      break
      ;;
  esac
done

if [ "$#" -ne 1 ] || [ -z "$1" ]; then
  usage
fi

formula="$1"
case "$formula" in
  *[!A-Za-z0-9@._+-]*|-*)
    echo "##[error]Invalid Homebrew formula name: '$formula'" >&2
    exit 2
    ;;
esac

if [ -n "$check_cmd" ]; then
  case "$check_cmd" in
    *[!A-Za-z0-9._+-]*|-*)
      echo "##[error]Invalid command name: '$check_cmd'" >&2
      exit 2
      ;;
  esac
  if command -v "$check_cmd" >/dev/null 2>&1; then
    echo "Reusing pre-installed command '$check_cmd' (skipping brew install $formula)."
    exit 0
  fi
else
  if brew list --versions "$formula" >/dev/null 2>&1; then
    echo "Reusing pre-installed Homebrew formula '$formula'."
    exit 0
  fi
fi

echo "Installing missing Homebrew formula '$formula' (auto-update and upgrades disabled)."
HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_INSTALL_UPGRADE=1 brew install "$formula"
