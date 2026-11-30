FROM python:3.12-slim@sha256:b18b261e1b4974b4f321451ad5251ded85abb22c2b8b262da527dda1d031ab30 AS builder
RUN pip install --no-cache-dir uv==0.11.32
WORKDIR /app
COPY pyproject.toml uv.lock README.md LICENSE ./
COPY src ./src
RUN uv sync --locked --no-dev --no-editable --python /usr/local/bin/python

# Optional voice recorder sidecar. Bookworm's older glibc keeps the binary
# compatible with the runtime image. LIBOPUS_BUNDLED builds the libopus sources
# shipped with libopus_sys and links them statically: the runtime image has no libopus.
FROM rust:1.90-slim-bookworm@sha256:64232e656c058f4468e8d024e990acff04f0fd5a5c0a88a574dc37773d7325c9 AS recorder
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake make \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /recorder
COPY recorder/Cargo.toml recorder/Cargo.lock ./
COPY recorder/src ./src
RUN LIBOPUS_BUNDLED=1 cargo build --release --locked

FROM python:3.12-slim@sha256:b18b261e1b4974b4f321451ad5251ded85abb22c2b8b262da527dda1d031ab30
RUN groupadd --gid 1000 mcp \
    && useradd --uid 1000 --gid 1000 --no-create-home mcp \
    && mkdir -p /state /run/discord-secrets /recordings \
    && chown mcp:mcp /state /run/discord-secrets /recordings \
    && chmod 700 /state /run/discord-secrets /recordings
COPY --from=builder /app/.venv /app/.venv
COPY --from=recorder /recorder/target/release/discord-history-recorder /app/bin/discord-history-recorder
ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
WORKDIR /app
USER 1000:1000
EXPOSE 19230
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["/usr/local/bin/python", "-c", "import urllib.request; urllib.request.urlopen('http://127.0.0.1:19230/healthz', timeout=3)"]
ENTRYPOINT ["/app/.venv/bin/discord-history-mcp"]
CMD ["--config", "/config/config.json", "serve", "--host", "0.0.0.0"]
