#!/usr/bin/env bash
# Shared by the Bash installers in a source checkout or extracted complete release.
release_dir() {
    (cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
}

enter_release() {
    cd -- "$(release_dir)" || return 1
    if [[ ! -f Cargo.toml && ! -x bin/rustmaid ]]; then
        echo "Expected a RustMaid source checkout or binary release." >&2
        return 1
    fi
}

native_binary() {
    local candidate
    if [[ -n ${PAGERMAID_BIN:-} ]]; then
        candidate=$PAGERMAID_BIN
    elif [[ -f Cargo.toml ]]; then
        candidate=${CARGO_TARGET_DIR:-target}/release/rustmaid
    else
        candidate=bin/rustmaid
    fi
    if [[ ! -x $candidate || -d $candidate ]]; then
        echo "Missing $candidate. Unpack the complete release, run 'cargo build --locked --release -p rustmaid -p pagermaid-legacy-host' in the source checkout, or set PAGERMAID_BIN." >&2
        return 1
    fi
    printf '%s/%s\n' "$(cd -- "$(dirname -- "$candidate")" && pwd -P)" "$(basename -- "$candidate")"
}
