# A cluster of one machine to try purr with, on anything that runs containers:
#
#   docker run -it --rm ghcr.io/beegass/purr
#
# Jobs run without limits there, since a container may not make control groups. With
# --privileged they are enforced. The build context has the binaries and libpmi shims for each
# architecture under TARGETARCH/, see .github/workflows/release.yml.
FROM debian:stable-slim
ARG TARGETARCH
COPY ${TARGETARCH}/purr /usr/local/bin/purr
COPY ${TARGETARCH}/purr-daemon /usr/local/bin/purr-daemon
COPY ${TARGETARCH}/lib/libpmi.so /usr/lib/purr/libpmi.so
COPY ${TARGETARCH}/lib/libpmi2.so /usr/lib/purr/libpmi2.so
COPY start.sh /usr/local/bin/start.sh
RUN purr links /usr/local/bin \
    && mkdir -p /usr/share/bash-completion/completions \
    && purr completions bash > /usr/share/bash-completion/completions/purr \
    && useradd --create-home --shell /bin/bash alice
WORKDIR /home/alice
ENTRYPOINT ["start.sh"]
CMD ["bash"]
