# =============================================================================
# Agent Portal shared-host controller: reconciles a host's sessions into
# worker pods.
#
# Build context: repository root, with CI's prebuilt controller binary at
# build-output/agent-portal-controller
# (`cargo build --release -p shared-host-controller`).
#   docker build -f deploy/kubernetes/controller.Dockerfile .
# =============================================================================

# Must provide a glibc at least as new as the CI build runner's (ubuntu-24.04).
FROM ubuntu:24.04

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY build-output/agent-portal-controller /usr/local/bin/agent-portal-controller

USER 65532:65532

ENTRYPOINT ["/usr/local/bin/agent-portal-controller"]
CMD ["run"]
