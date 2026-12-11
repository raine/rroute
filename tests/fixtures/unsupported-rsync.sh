#!/bin/sh
if [ "$#" = 1 ] && [ "$1" = --version ]; then
    printf '%s\n' "$FIXTURE_RSYNC_VERSION"
    exit 0
fi
touch "$FIXTURE_ROOT/unsupported-transfer"
exit 99
