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
COPY examples/ping/ examples/ping/
COPY languages/built-in/ languages/built-in/
COPY utils/ utils/

FROM builder AS build-core
RUN rustup target add wasm32-unknown-unknown \
    && bash utils/package.sh core /tmp/core.tar.gz \
    && mkdir /release && tar -xzf /tmp/core.tar.gz -C /release

FROM builder AS build-legacy
COPY pagermaid/assets/gm_policy.csv pagermaid/assets/gm_model.conf pagermaid/assets/
COPY pagermaid/_legacy_emoji.txt pagermaid/_legacy_emoji.txt
COPY pagermaid/web/html/*.html pagermaid/web/html/
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends python3-dev python3-venv tzdata \
    && rm -rf /var/lib/apt/lists/* && python3 -m venv /tmp/build-env
RUN PYO3_PYTHON=/tmp/build-env/bin/python bash utils/package.sh legacy /tmp/legacy.tar.gz \
    && mkdir /release && tar -xzf /tmp/legacy.tar.gz -C /release

FROM debian:bookworm-slim AS core
# The legacy parent link lets both mount destinations reach the same workdir.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libgcc-s1 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 rustmaid \
    && useradd --uid 10001 --gid rustmaid --home-dir /rustmaid --no-create-home rustmaid \
    && install -d -m 0755 /rustmaid \
    && install -d -m 0700 -o rustmaid -g rustmaid /rustmaid/workdir \
    && ln -s /rustmaid /pagermaid \
    && ln -s /opt/rustmaid /opt/pagermaid
COPY --from=build-core /release/ /opt/rustmaid/
COPY utils/docker-config.sh /usr/local/bin/rustmaid-entrypoint
ENV PATH="/opt/rustmaid/bin:${PATH}"
WORKDIR /rustmaid/workdir
USER 10001:10001
RUN /opt/rustmaid/bin/rustmaid --version \
    && test -r /opt/rustmaid/examples/ping/plugin.wasm \
    && ! command -v python3 && ! command -v python \
    && test -z "$(find /usr/lib -name 'libpython*.so*' -print -quit)"
ENTRYPOINT ["/bin/sh", "/usr/local/bin/rustmaid-entrypoint"]
CMD ["run"]

# Selected explicitly via --target legacy.
FROM core AS legacy
USER root
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends libpython3.11 python3-venv tzdata \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build-legacy /release/ /opt/rustmaid/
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

FROM core AS runtime
