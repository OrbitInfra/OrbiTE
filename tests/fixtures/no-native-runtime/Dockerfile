FROM ubuntu:24.04
# No rdma-core or NVIDIA runtime packages. C headers alone let the lib-suite's
# fake-provider fixtures compile; they cannot satisfy a dlopen.
# The base needs a CA bundle to bootstrap HTTPS. The alternate mirror serves
# the same Ubuntu-signed archives, including security updates.
RUN --mount=type=bind,source=ca-certificates.crt,target=/etc/ssl/certs/ca-certificates.crt \
    --mount=type=bind,source=install-native-deps.sh,target=/tmp/install-native-deps.sh \
    sed -i 's|^URIs: http://|URIs: https://|' /etc/apt/sources.list.d/ubuntu.sources && \
    ORBITE_APT_FALLBACK_MIRROR=https://azure.archive.ubuntu.com/ubuntu RUNNER_TEMP=/tmp/orbite-apt \
      bash /tmp/install-native-deps.sh gcc libc6-dev python3 python3-venv binutils && \
    rm -rf /tmp/orbite-apt /var/lib/apt/lists/*
COPY headers/ /usr/include/
RUN python3 -m venv /opt/python
ENV PATH="/opt/python/bin:$PATH"
