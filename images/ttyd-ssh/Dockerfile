# syntax=docker/dockerfile:1
FROM debian:bookworm-slim AS build

ARG TTYD_COMMIT=40e79c706be14029b391f369bee6613c31667abb
ARG TTYD_TARBALL_SHA256=1f6f53a5021a2cee4af9b975f3dc7a3185bd261c23a84f7b680285f6c1a50341
ARG LWS_COMMIT=4415e84c095857629863804e941b9e1c2e9347ef
ARG LWS_TARBALL_SHA256=a85b3dbcf42b97722f829538acffca50d77441cec5e76b8223ac36611ae10332

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential ca-certificates cmake curl libjson-c-dev libssl-dev \
        libuv1-dev zlib1g-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Use upstream libwebsockets with OpenSSL explicitly selected.  The upstream
# ttyd Linux binary instead uses Mbed TLS 2.x and must not provide this mTLS
# boundary.
RUN curl --fail --location --silent --show-error --retry 3 \
        --output lws.tar.gz "https://codeload.github.com/warmcat/libwebsockets/tar.gz/${LWS_COMMIT}" \
    && echo "${LWS_TARBALL_SHA256}  lws.tar.gz" | sha256sum --check --strict \
    && mkdir lws \
    && tar --extract --file lws.tar.gz --gzip --strip-components=1 --directory lws \
    && grep -Fxq 'set(LIBWEBSOCKETS_LIBRARIES websockets websockets_shared)' lws/cmake/libwebsockets-config.cmake.in \
    && sed -i 's/set(LIBWEBSOCKETS_LIBRARIES websockets websockets_shared)/set(LIBWEBSOCKETS_LIBRARIES websockets)/' lws/cmake/libwebsockets-config.cmake.in \
    && cmake -S lws -B lws-build \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr/local \
        -DLWS_WITH_EVLIB_PLUGINS=OFF -DLWS_WITH_LIBUV=ON -DLWS_WITH_MBEDTLS=OFF \
        -DLWS_WITH_SHARED=OFF \
        -DLWS_WITH_SSL=ON -DLWS_WITHOUT_TESTAPPS=ON \
    && cmake --build lws-build --parallel \
    && cmake --install lws-build \
    && grep --quiet '^LWS_WITH_EVLIB_PLUGINS:BOOL=OFF$' lws-build/CMakeCache.txt \
    && grep --quiet '^LWS_WITH_SSL:BOOL=ON$' lws-build/CMakeCache.txt \
    && grep --quiet '^LWS_WITH_MBEDTLS:BOOL=OFF$' lws-build/CMakeCache.txt

COPY activation.h activation.patch listen.c ./
RUN curl --fail --location --silent --show-error --retry 3 \
        --output ttyd.tar.gz "https://codeload.github.com/tsl0922/ttyd/tar.gz/${TTYD_COMMIT}" \
    && echo "${TTYD_TARBALL_SHA256}  ttyd.tar.gz" | sha256sum --check --strict \
    && mkdir ttyd \
    && tar --extract --file ttyd.tar.gz --gzip --strip-components=1 --directory ttyd \
    && cp activation.h ttyd/src/ \
    && patch --batch --fuzz=0 -p1 -d ttyd < activation.patch \
    && cc -Os -Wall -Wextra -Werror -o mwc-listen listen.c \
    && cmake -S ttyd -B ttyd-build \
        -DCMAKE_BUILD_TYPE=Release -DCMAKE_PREFIX_PATH=/usr/local \
    && cmake --build ttyd-build --parallel \
    && ldd ttyd-build/ttyd | grep --quiet 'libssl.so'

FROM debian:bookworm-slim

ARG TTYD_COMMIT=40e79c706be14029b391f369bee6613c31667abb
LABEL org.opencontainers.image.source="https://github.com/tsl0922/ttyd" \
      org.opencontainers.image.revision="${TTYD_COMMIT}"

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        libjson-c5 libssl3 libuv1 nginx-light openssh-client zlib1g \
    && rm -rf /var/lib/apt/lists/*

COPY --from=build /src/ttyd-build/ttyd /usr/libexec/ttyd
COPY --from=build /src/mwc-listen /usr/local/bin/mwc-listen
COPY --chmod=0755 ttyd.sh /usr/bin/ttyd
COPY nginx.conf /etc/mwc-http-proxy.conf
COPY start.sh /usr/local/bin/mwc-ttyd-start
RUN chmod 0755 /usr/local/bin/mwc-ttyd-start \
    && mkdir -p /etc/mwc-http-routes

USER root
EXPOSE 7681
WORKDIR /root
ENTRYPOINT ["/usr/bin/ttyd"]
CMD ["-W", "bash"]
