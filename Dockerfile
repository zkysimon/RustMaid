# syntax=docker/dockerfile:1
ARG RUST_VERSION=1.100.1
FROM rust:${RUST_VERSION}-bookworm AS builder
RUN apt-get update && apt-get install -y --no-install-recommends jq cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock config.gen.yml INSTALL.md LICENSE NOTICE.md ./
COPY LICENSES/ LICENSES/
COPY crates/ crates/
COPY compat/python/ compat/python/
COPY languages/built-in/ languages/built-in/
COPY utils/ utils/

COPY pagermaid/assets/gm_policy.csv pagermaid/assets/gm_model.conf pagermaid/assets/
COPY pagermaid/_legacy_emoji.txt pagermaid/_legacy_emoji.txt
COPY pagermaid/web/html/*.html pagermaid/web/html/
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends python3-dev python3-venv tzdata \
    && rm -rf /var/lib/apt/lists/* && python3 -m venv /tmp/build-env
RUN PYO3_PYTHON=/tmp/build-env/bin/python bash utils/package.sh /tmp/rustmaid.tar.gz \
    && mkdir /release && tar -xzf /tmp/rustmaid.tar.gz -C /release

FROM debian:bookworm-slim AS runtime
# The legacy parent link lets both mount destinations reach the same workdir.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libgcc-s1 libpython3.11 python3-venv tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 rustmaid \
    && useradd --uid 10001 --gid rustmaid --home-dir /rustmaid --no-create-home rustmaid \
    && install -d -m 0755 /rustmaid \
    && install -d -m 0700 -o rustmaid -g rustmaid /rustmaid/workdir \
    && ln -s /rustmaid /pagermaid \
    && ln -s /opt/rustmaid /opt/pagermaid
COPY --from=builder /release/ /opt/rustmaid/
COPY utils/docker-config.sh /usr/local/bin/rustmaid-entrypoint
ENV PATH="/opt/rustmaid/bin:${PATH}"
WORKDIR /rustmaid/workdir
ENV VIRTUAL_ENV=/opt/rustmaid/venv
# pip already compiles the read-only base image venv. Avoid two wheels
# claiming the same cache paths there; keep every original dependency hash.
# The complete lock and its checked caches remain in /opt for managed updates.
RUN python3 -m venv "$VIRTUAL_ENV" \
    && grep -v '^rustmaid_sdk_bytecode==' /opt/rustmaid/legacy/requirements.txt > /tmp/rustmaid-venv.lock \
    && "$VIRTUAL_ENV/bin/python" -m pip install --no-cache-dir --no-index --only-binary=:all: --require-hashes \
       --find-links=/opt/rustmaid/legacy/wheels -r /tmp/rustmaid-venv.lock \
    && rm -f /tmp/rustmaid-venv.lock \
    && /opt/rustmaid/bin/pagermaid-legacy-host --version
ENV PATH="/opt/rustmaid/venv/bin:${PATH}" \
    RUSTMAID_LEGACY_DEPS=.rustmaid-python/gnu
USER 10001:10001
ENTRYPOINT ["/bin/sh", "/usr/local/bin/rustmaid-entrypoint"]
CMD ["run"]
