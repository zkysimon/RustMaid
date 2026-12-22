# syntax=docker/dockerfile:1
# Build context: extracted GNU release archives and utils/docker-config.sh.
FROM ubuntu:22.04 AS core
# The legacy parent link lets both mount destinations reach the same workdir.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       ca-certificates libgcc-s1 libstdc++6 tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 rustmaid \
    && useradd --uid 10001 --gid rustmaid --home-dir /rustmaid --no-create-home rustmaid \
    && install -d -m 0755 /rustmaid \
    && install -d -m 0700 -o rustmaid -g rustmaid /rustmaid/workdir \
    && ln -s /rustmaid /pagermaid \
    && ln -s /opt/rustmaid /opt/pagermaid

COPY core/ /opt/rustmaid/
COPY --chmod=0444 core-scope /opt/rustmaid/.image-release-updates
COPY --chmod=0755 docker-config.sh /usr/local/bin/rustmaid-entrypoint
ENV PATH="/opt/rustmaid/bin:$PATH"
WORKDIR /rustmaid/workdir
USER 10001:10001
ENTRYPOINT ["/bin/sh", "/usr/local/bin/rustmaid-entrypoint"]
CMD ["run"]

FROM core AS legacy
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
       libpython3.10 python3.10-venv \
    && rm -rf /var/lib/apt/lists/*
COPY legacy/ /opt/rustmaid/
COPY --chmod=0444 legacy-scope /opt/rustmaid/.image-release-updates
ENV VIRTUAL_ENV=/opt/rustmaid/venv
RUN --network=none /usr/bin/python3.10 -m venv "$VIRTUAL_ENV" \
    && "$VIRTUAL_ENV/bin/python" -I -m pip install --disable-pip-version-check --no-cache-dir \
       --no-index --only-binary=:all: --require-hashes --find-links=/opt/rustmaid/legacy/wheels \
       -r /opt/rustmaid/legacy/requirements.txt \
    && "$VIRTUAL_ENV/bin/python" -I -m pip check
ENV PYTHONHOME=/usr \
    RUSTMAID_LEGACY_DEPS=.rustmaid-python/gnu \
    PATH="$VIRTUAL_ENV/bin:$PATH"
USER 10001:10001
