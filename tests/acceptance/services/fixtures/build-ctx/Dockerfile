# Multi-stage build over a 50 MiB random context file (payload.bin, written by
# stage-hook.sh; not committed). The image's /built is that file, so
# `docker run --rm nfx/b1 sha256sum /built` must equal sha256 of payload.bin.
# The `RUN sleep 5` layer makes a cold build visibly slower than a cached one
# (EP-04 c2, PERF-11b).
FROM alpine:3.25@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc AS hash
COPY payload.bin /payload.bin
RUN sleep 5 && sha256sum /payload.bin | cut -d' ' -f1 > /digest

FROM busybox:1.38@sha256:850f8d5ddea5167d5818f023fbbf809d9dcffc9d3c844e597e26b27b401ab7d5
COPY --from=hash /payload.bin /built
COPY --from=hash /digest /digest
CMD ["cat", "/digest"]
