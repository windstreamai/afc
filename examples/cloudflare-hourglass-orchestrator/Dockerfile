FROM --platform=linux/amd64 node:22-trixie-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates python3 python3-venv ripgrep tar gzip \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /workspace /opt/hourglass \
    && chown -R node:node /workspace

COPY container/agent.mjs /opt/hourglass/agent.mjs

USER node
WORKDIR /workspace
EXPOSE 8080

ENTRYPOINT ["node", "/opt/hourglass/agent.mjs"]
