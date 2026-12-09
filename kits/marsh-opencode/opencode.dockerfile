# OpenCode Kit: the DHI Node.js runtime base plus the Kit VM floor (Docker
# Engine, which runs this Kit's jobs from this same image), the POSIX tools,
# the build toolchain a project's gate needs (make, gcc, python3), ripgrep, and
# poppler-utils (pdftoppm, pdftotext), assembled from Debian packages in a -dev
# build stage (image-base/assemble-packages.sh), plus the pinned OpenCode
# release binary.
FROM dhi.io/node:26-debian13@sha256:c20350296f22c621dfe9dea5fc50d149721b6261c20a1862e069caf076ab2b47 AS base

FROM dhi.io/debian-base:trixie-dev@sha256:88e81eebaedfebdb241100cbbdf393aa5841fed895fdbd386720d733d6c66d23 AS packages
COPY --from=base /var/lib/dpkg /base/dpkg
COPY --from=base /etc/passwd /etc/group /base/etc/
COPY image-base /tmp/marsh-image-base
RUN sh /tmp/marsh-image-base/assemble-packages.sh /base /rootfs @kit-vm @userland @devtools ripgrep poppler-utils

FROM dhi.io/debian-base:trixie-dev@sha256:88e81eebaedfebdb241100cbbdf393aa5841fed895fdbd386720d733d6c66d23 AS build
ARG OPENCODE_VERSION
ARG TARGETARCH
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates
WORKDIR /tmp/marsh-opencode-download
RUN case "$TARGETARCH" in \
      amd64) target=linux-x64 ;; \
      arm64) target=linux-arm64 ;; \
      *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && mkdir -p /out/usr/local/bin /out/usr/local/share/licenses/opencode /out/opt/marsh/opencode \
 && curl -fsSL "https://github.com/anomalyco/opencode/releases/download/v${OPENCODE_VERSION}/opencode-${target}.tar.gz" \
      -o opencode.tar.gz \
 && tar -xzf opencode.tar.gz -C /out/usr/local/bin opencode \
 && chmod 0755 /out/usr/local/bin/opencode \
 && actual=$(/out/usr/local/bin/opencode --version) \
 && case "$actual" in \
      "$OPENCODE_VERSION"|"v$OPENCODE_VERSION"|*"$OPENCODE_VERSION"*) ;; \
      *) echo "opencode --version ($actual) does not match $OPENCODE_VERSION" >&2; exit 1 ;; \
    esac \
 && curl -fsSL "https://raw.githubusercontent.com/anomalyco/opencode/v${OPENCODE_VERSION}/LICENSE" \
      -o /out/usr/local/share/licenses/opencode/LICENSE
COPY --chmod=0644 mcp-gateway-proxy.mjs /out/opt/marsh/opencode/mcp-gateway-proxy.mjs

# Docker Compose plugin, pinned with a SHA-256 (image-base/docker-compose.sh).
# The image already has the docker CLI (docker-ce-cli from kit-vm.packages).
FROM dhi.io/debian-base:trixie-dev@sha256:88e81eebaedfebdb241100cbbdf393aa5841fed895fdbd386720d733d6c66d23 AS compose
ARG TARGETARCH
COPY image-base/docker-compose.sh /tmp/docker-compose.sh
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates \
 && sh /tmp/docker-compose.sh /out

FROM base AS image
COPY --from=packages /rootfs/ /
COPY dhi-notices /usr/local/share/licenses/marsh-dhi
COPY --from=compose /out/ /usr/local/
COPY --from=build /out/usr/local/bin/ /usr/local/bin/
COPY --from=build /out/usr/local/share/licenses/ /usr/local/share/licenses/
COPY --from=build /out/opt/marsh/ /opt/marsh/
COPY --chmod=0755 marsh-entrypoint.sh /usr/local/bin/marsh-opencode
LABEL com.docker.sandboxes.start-docker=true
# The marsh Kit contract this image implements (marsh_contracts::kit_source):
# `marsh kit upgrade` moves a packaged command only to a supported one.
LABEL org.marsh.kit.contract=1
ENV IS_SANDBOX=1 OPENCODE_DISABLE_AUTOUPDATE=1 \
    PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
USER agent
WORKDIR /home/agent/workspace
ENTRYPOINT ["/usr/local/bin/marsh-opencode"]

# Exercise the installed runtime and commands before publishing.
FROM image AS smoke
USER root
RUN --mount=type=bind,source=image-base/smoke.sh,target=/tmp/smoke.sh sh /tmp/smoke.sh node rg make gcc python3 python opencode \
 && docker --version && docker compose version \
 && pdftoppm -v 2>/dev/null && pdftotext -v 2>/dev/null
USER agent
RUN test -r /opt/marsh/opencode/mcp-gateway-proxy.mjs && test -x /usr/local/bin/marsh-opencode

FROM image
RUN --mount=type=bind,from=smoke,source=/smoke.ok,target=/tmp/smoke.ok test -f /tmp/smoke.ok
