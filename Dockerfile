FROM astral/uv:0.11 AS uv
FROM python:3.12-slim-bookworm AS base

ENV PAGERMAID_DIR=/pagermaid \
    VIRTUAL_ENV=/opt/pagermaid-venv \
    PYTHONUNBUFFERED=1 \
    SHELL=/bin/bash \
    TZ=Asia/Shanghai
ENV PATH="/opt/pagermaid-venv/bin:${PATH}:/usr/games"
COPY --from=uv /uv /usr/local/bin/uv

FROM base AS dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential cargo git libffi-dev libssl-dev pkg-config \
        libjpeg-dev libtiff-dev libopenjp2-7-dev libfreetype6-dev liblcms2-dev \
        libwebp-dev libharfbuzz-dev libfribidi-dev libxcb1-dev libimagequant-dev \
        libraqm-dev libxslt1-dev libxml2-dev tcl8.6-dev zlib1g-dev \
    && python -m venv "$VIRTUAL_ENV"
WORKDIR /tmp/dependencies
COPY pyproject.toml uv.lock ./
RUN UV_PROJECT_ENVIRONMENT="$VIRTUAL_ENV" uv sync --locked --inexact --no-cache

WORKDIR /tmp/pagermaid-source
COPY . .
RUN python build.py --output /opt/pagermaid-release

FROM base
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        bash ca-certificates curl ffmpeg figlet fortune-mod fortunes-min g++ git imagemagick \
        iputils-ping libmagic1 libzbar0 locales neofetch openssl redis-server sudo \
        tesseract-ocr tesseract-ocr-chi-sim tesseract-ocr-eng tini tzdata wget \
    && localedef -i zh_CN -f UTF-8 zh_CN.UTF-8 \
    && ln -snf /usr/share/zoneinfo/Asia/Shanghai /etc/localtime \
    && groupadd --gid 10001 pagermaid \
    && useradd --uid 10001 --gid pagermaid --create-home --home-dir /pagermaid --shell /bin/bash pagermaid \
    && install -d -o pagermaid -g pagermaid /pagermaid/workdir \
    && rm -rf /var/lib/apt/lists/*
ENV LANG=zh_CN.UTF-8
COPY --from=dependencies --chown=pagermaid:pagermaid /opt/pagermaid-venv /opt/pagermaid-venv
WORKDIR /pagermaid/workdir
COPY --from=dependencies --chown=pagermaid:pagermaid /opt/pagermaid-release/ ./
ENTRYPOINT ["tini", "--", "bash", "utils/docker-config.sh"]
