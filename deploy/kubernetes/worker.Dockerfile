# =============================================================================
# Agent Portal shared-host worker: runs one Claude or Codex session per pod.
#
# Build context: repository root, with CI's prebuilt launcher binary at
# build-output/agent-portal (`cargo build --release -p agent-portal`).
#   docker build -f deploy/kubernetes/worker.Dockerfile .
# =============================================================================

# Must provide a glibc at least as new as the CI build runner's (ubuntu-24.04).
FROM ubuntu:24.04

# Provider CLI versions the Portal SDKs are tested against.
ARG CLAUDE_CODE_VERSION=2.1.357
ARG CODEX_VERSION=0.180.0

# Tools the agents expect to find in a development workspace.
RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    git \
    jq \
    less \
    nodejs \
    npm \
    openssh-client \
    python3 \
    ripgrep \
    && rm -rf /var/lib/apt/lists/*

RUN npm install -g --omit=dev \
    "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
    "@openai/codex@${CODEX_VERSION}" \
    && npm cache clean --force

COPY build-output/agent-portal /usr/local/bin/agent-portal
COPY deploy/kubernetes/worker-entrypoint.sh /usr/local/bin/portal-worker-entrypoint

# The pod runs as 1001 with the user's workspace volume as $HOME.
RUN useradd -M -u 1001 -d /workspace -s /bin/bash worker && \
    mkdir -p /workspace && chown 1001:1001 /workspace

USER 1001:1001
WORKDIR /workspace
ENV HOME=/workspace

ENTRYPOINT ["/usr/local/bin/portal-worker-entrypoint"]
CMD ["--help"]
