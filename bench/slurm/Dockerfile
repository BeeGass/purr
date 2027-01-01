FROM ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd

# A new private MUNGE key is generated for each container at startup.
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        slurm-wlm slurm-client slurmctld slurmd munge jq iproute2 procps passwd \
        bsdextrautils util-linux python3 \
    && rm -rf /var/lib/apt/lists/* /etc/munge/munge.key
