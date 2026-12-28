# The MPI libraries of a distribution, and the program of `mpicheck.c` built with each of them,
# as `/opt/check/NAME`.
#   docker build --build-arg BASE=debian:12 tests/mpi
ARG BASE=ubuntu:26.04
FROM ${BASE}
RUN if command -v apt-get >/dev/null; then \
        apt-get update \
        && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
            mpich libmpich-dev openmpi-bin libopenmpi-dev libpmix-dev gcc libc6-dev procps \
        && apt-get clean && rm -rf /var/lib/apt/lists/*; \
    else \
        dnf install -y mpich-devel openmpi-devel mvapich2-devel pmix gcc procps-ng \
        && dnf clean all; \
    fi \
    && useradd --create-home --uid 1001 mpi
COPY mpicheck.c /src/mpicheck.c
RUN mkdir /opt/check \
    && for cc in /usr/bin/mpicc.mpich /usr/bin/mpicc.openmpi /usr/lib64/*/bin/mpicc; do \
        [ -x "$cc" ] || continue; \
        name=${cc##*mpicc.}; \
        [ "$name" != "$cc" ] || { name=${cc%/bin/mpicc}; name=${name##*/}; }; \
        "$cc" -O1 -Wall -Werror -o "/opt/check/$name" /src/mpicheck.c || exit 1; \
    done \
    && ls /opt/check
