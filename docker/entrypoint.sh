#!/bin/sh
set -e

# `meshgpu start` requires an identity key. Generate one on first run so the
# container is usable with a single command. Persist /home/meshgpu/.meshgpu
# with a volume to keep the identity (and peers/trust) across restarts.
if [ "$1" = "start" ] && [ ! -f "$HOME/.meshgpu/identity.key" ]; then
    meshgpu init
fi

exec meshgpu "$@"
