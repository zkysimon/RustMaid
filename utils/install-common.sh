# Helpers for the host-side installers and the container entrypoint.
enter_release() {
    cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." || return 1
    if [[ ! -f build.py || ! -f config.gen.yml || ! -f requirements.txt || ! -f pagermaid/__main__.py ]]; then
        echo "请在 PagerMaid 源码或发布目录中运行脚本。" >&2
        return 1
    fi
}

install_requirements() {
    local python=$1 requirements=$2
    if command -v uv >/dev/null; then
        uv pip install --python "$python" -r "$requirements"
    else
        "$python" -m pip install -r "$requirements"
    fi
}
