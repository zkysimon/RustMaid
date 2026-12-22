#!/bin/sh
set -eu
umask 077
if [ "$#" -eq 0 ]; then set -- run; fi
exec /opt/rustmaid/bin/rustmaid "$@"
