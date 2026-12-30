#!/usr/bin/env bash
# Copyright 2026 Aleksandr Iushmanov (@izeren)
# SPDX-License-Identifier: Apache-2.0
#
# Install the Tauri system packages on a CI runner from an Ubuntu snapshot, so
# that each run gets the same package versions.
# Raise SNAPSHOT only to a date that is at least 14 days old.
set -euo pipefail

SNAPSHOT=20261215T000000Z

# This script replaces the package sources of the machine.
if [[ "${GITHUB_ACTIONS:-}" != "true" ]]; then
  echo "ci-linux-deps.sh: run this only on a CI runner" >&2
  exit 1
fi

# shellcheck source=/dev/null
. /etc/os-release

sudo rm -f /etc/apt/sources.list /etc/apt/sources.list.d/*
sudo tee /etc/apt/sources.list.d/snapshot.sources >/dev/null <<SOURCES
Types: deb
URIs: https://snapshot.ubuntu.com/ubuntu/${SNAPSHOT}/
Suites: ${VERSION_CODENAME} ${VERSION_CODENAME}-updates ${VERSION_CODENAME}-security
Components: main universe
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
SOURCES

sudo apt-get update
sudo apt-get install -y \
  libwebkit2gtk-4.1-dev \
  libssl-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  libxdo-dev \
  libdbus-1-dev \
  build-essential \
  curl \
  wget \
  file
