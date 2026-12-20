#!/usr/bin/env bash
set -euo pipefail
source "$(dirname -- "$0")/install-common.sh"
enter_release
umask 077
mkdir -p data plugins
bash utils/configure.sh --container
if [[ ! -e data/install.lock && ! -e install.lock ]]; then
    printf 'PagerMaid\n' > data/install.lock
fi

python=${PAGERMAID_PYTHON:-python3}
# A full workdir bind hides the image's ABI-matched extension. Compile the
# mounted sources for this container, including existing storage overrides.
if [[ -r /proc/self/mountinfo ]] && awk '$5 == "/pagermaid/workdir" { mounted = 1 } END { exit !mounted }' /proc/self/mountinfo; then
    "$python" build.py --native-only
fi
if [[ -s requirements2.txt ]]; then
    install_requirements "$python" requirements2.txt
elif [[ -s data/requirements2.txt ]]; then
    install_requirements "$python" data/requirements2.txt
fi
exec "$python" -m pagermaid "$@"
