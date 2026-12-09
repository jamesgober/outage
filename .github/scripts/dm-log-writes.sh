#!/usr/bin/env bash
# Loads the dm-log-writes and dm-flakey kernel modules, and the tools of the
# file system named as the first argument. Exits 1 when a module cannot be
# loaded: a job that needs it must never pass by skipping.
set -eu
uname -r
here="$(cd "$(dirname "$0")" && pwd)"
if [ "${1:-ext4}" = xfs ]; then
  bash "$here/apt-install.sh" --update xfsprogs
fi
if ! sudo modprobe dm-log-writes; then
  echo "dm-log-writes is not loaded; trying linux-modules-extra-$(uname -r)"
  bash "$here/apt-install.sh" --update "linux-modules-extra-$(uname -r)" || true
fi
if ! sudo modprobe dm-log-writes; then
  echo "::error::this runner's kernel ($(uname -r)) has no dm-log-writes module"
  exit 1
fi
sudo dmsetup targets | grep '^log-writes'
if ! sudo modprobe dm-flakey; then
  echo "::error::this runner's kernel ($(uname -r)) has no dm-flakey module"
  exit 1
fi
sudo dmsetup targets | grep '^flakey'
