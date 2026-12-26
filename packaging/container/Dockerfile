# A cluster of one machine to try purr with, on anything that runs containers:
#
#   docker run -it --rm ghcr.io/beegass/purr
#
# Jobs run without limits there, since a container may not make control groups. With
# --privileged they are enforced. The build context has the program for each architecture as
# TARGETARCH/purr, see .github/workflows/release.yml.
FROM debian:stable-slim
ARG TARGETARCH
COPY ${TARGETARCH}/purr /usr/local/bin/purr
COPY start.sh /usr/local/bin/start.sh
RUN purr links /usr/local/bin && useradd --create-home --shell /bin/bash alice
WORKDIR /home/alice
ENTRYPOINT ["start.sh"]
CMD ["bash"]
