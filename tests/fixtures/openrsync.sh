#!/bin/sh
if [ "$#" = 1 ] && [ "$1" = --version ]; then
    printf '%s\n' 'openrsync: protocol version 29' 'rsync version 2.6.9 compatible'
    exit 0
fi
touch "$FIXTURE_ROOT/unsupported-transfer"
exit 99
