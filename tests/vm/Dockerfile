# QEMU/KVM plus an Ubuntu guest, run inside an unprivileged container.
#   docker build -t purr-vmtest tests/vm
# The guest userland has the same release (hence glibc) as the build host.
ARG BASE=ubuntu:26.04

# Guest userland: this stage's filesystem becomes the VM's root disk.
FROM ${BASE} AS guest
ARG EXTRA_PACKAGES=""
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        dbus dbus-user-session iproute2 iputils-ping kmod libpam-systemd nftables openssh-client \
        openssh-server openssl \
        procps systemd systemd-container \
        ${EXTRA_PACKAGES} \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* /usr/share/doc/* /usr/share/man/* /usr/share/locale/*
RUN userdel --remove ubuntu \
    && for spec in alice:1001 bob:1002 carol:1003; do \
        name=${spec%:*}; id=${spec#*:}; \
        groupadd --gid "$id" "$name" \
        && useradd --create-home --shell /bin/bash --uid "$id" --gid "$id" "$name" || exit 1; \
    done \
    && systemd-machine-id-setup \
    && systemctl mask getty.target ssh.service ssh.socket \
    && mkdir /in /out /.vmctl
COPY --chmod=0755 init /init

FROM ${BASE} AS probe
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        gcc libc6-dev linux-libc-dev
COPY probe.c /src/probe.c
RUN gcc -O2 -Wall -Wextra -Werror -o /purr-probe /src/probe.c

# Distribution kernel and the modules the guest needs. A stage of its own, so
# that editing the guest does not download it again.
FROM ${BASE} AS kernel
ARG KVER=""
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends kmod
COPY kernel.sh /usr/local/bin/kernel.sh
RUN bash /usr/local/bin/kernel.sh /kernel "${KVER}"

# The root disk image.
FROM ${BASE} AS disk
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        e2fsprogs kmod qemu-utils
COPY --from=guest / /rootfs
COPY --from=probe /purr-probe /rootfs/usr/local/bin/purr-probe
COPY --from=kernel /kernel /kernel
COPY mkdisk.sh /usr/local/bin/mkdisk.sh
RUN bash /usr/local/bin/mkdisk.sh /rootfs /kernel /vm && rm -rf /rootfs /kernel

FROM ${BASE}
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        gnu-coreutils qemu-system-x86 \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/* /usr/share/doc/* /usr/share/man/*
COPY --from=disk /vm/ /vm/
COPY --chmod=0755 entry.sh /vm/entry.sh
ENTRYPOINT ["/vm/entry.sh"]
