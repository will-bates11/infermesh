#!/bin/sh
set -e

# `infermesh start` requires an identity key. Generate one on first run so the
# container is usable with a single command. Persist /home/infermesh/.infermesh
# with a volume to keep the identity (and peers/trust) across restarts.
if [ "$1" = "start" ] && [ ! -f "$HOME/.infermesh/identity.key" ]; then
    infermesh init
fi

exec infermesh "$@"
