FROM dhi.io/rust:1.96.1-debian13-dev@sha256:56787f4c2729cb5e046f4928fb69b95ee37a865d9250f8b78920277c198c1c08 AS rust-toolchain

FROM dhi.io/postgres:17-debian13-dev@sha256:44f013f659da46e07e993eb43104edb5f53ce6b8ba47e137fdb2c5ca4145b46a AS postgres-runtime
ENV PATH="/usr/lib/postgresql/17/bin:${PATH}"

FROM postgres-runtime AS build
ENV CARGO_HOME=/tmp/tokencraft-cargo \
    CARGO_TARGET_DIR=/tmp/tokencraft-target
# The hardened Rust image installs the toolchain under /usr/local without rustup.
COPY --from=rust-toolchain /usr/local/ /usr/local/
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl gcc gzip jq libc6-dev openssl python3 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY --chown=postgres:postgres . .
USER postgres
ARG SOURCE_REVISION
RUN python3 scripts/native_package.py --output /tmp/packages ${SOURCE_REVISION:+--source-revision="$SOURCE_REVISION"} \
    && mkdir /tmp/tokencraft-package \
    && tar -xzf /tmp/packages/tokencraft-*.tar.gz -C /tmp/tokencraft-package --strip-components=1

FROM dhi.io/node:22-debian13@sha256:9e26ae79c3abb3a615f4d3a6641764638fb64126c1471baaef575047523c1555 AS node-runtime

FROM dhi.io/debian-base:trixie-debian13@sha256:20f5c07f5840c059214bfe1c56063795e0af65785bb358bce5c136485a3cab82 AS gateway
LABEL org.opencontainers.image.title="TokenCraft gateway" \
      org.opencontainers.image.licenses="AGPL-3.0-only"
# The base has a shell and CA certificates but no package manager. Node.js also needs libstdc++.
COPY --from=node-runtime /usr/lib/x86_64-linux-gnu/libstdc++.so.6* /usr/lib/x86_64-linux-gnu/
WORKDIR /opt/tokencraft
COPY --from=build /tmp/tokencraft-package/LICENSE /tmp/tokencraft-package/SECURITY.md /tmp/tokencraft-package/VERSION.json ./
COPY --from=build /tmp/tokencraft-package/catalog/ ./catalog/
COPY --from=build /tmp/tokencraft-package/contracts/ ./contracts/
COPY --from=build /tmp/tokencraft-package/deploy/postgres/ ./deploy/postgres/
COPY --from=build /tmp/tokencraft-package/bin/api-gateway /tmp/tokencraft-package/bin/admin-cli /usr/local/bin/
COPY --from=node-runtime /usr/bin/node /usr/local/bin/node
COPY --from=build /tmp/tokencraft-package/plugins/providers/inference/ ./plugins/providers/inference/
COPY deploy/container/provider-pilot.mjs deploy/cloudflare/artcraft-inference.json ./
USER 65532:65532
EXPOSE 4000
ENTRYPOINT ["api-gateway"]

FROM postgres-runtime AS demo
LABEL org.opencontainers.image.title="TokenCraft local demo" \
      org.opencontainers.image.licenses="AGPL-3.0-only"
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl jq openssl socat \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o postgres -g postgres -m 0700 /var/lib/postgresql/data/tokencraft
WORKDIR /opt/tokencraft
COPY --from=build /tmp/tokencraft-package/ ./
ENV PATH="/opt/tokencraft/bin:${PATH}"
COPY --chmod=0755 deploy/container/run-demo.sh /usr/local/bin/tokencraft-container-demo
USER postgres
EXPOSE 14000
STOPSIGNAL SIGTERM
ENTRYPOINT ["tokencraft-container-demo"]
