/* A small MPI program for checking how ranks are connected: `mpicheck [MODE [RANK [CODE]]]`.
 * hello (default): every rank says who it is, after a ring of messages and a sum over all.
 * abort: RANK calls MPI_Abort with CODE while the others wait for it.
 * segv: RANK crashes while the others wait for it.
 * exit: RANK leaves with CODE, without MPI_Finalize, while the others wait for it.
 * sleep: every rank waits, so that a signal or a cancel finds them running. */
#include <mpi.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv) {
    const char *mode = argc > 1 ? argv[1] : "hello";
    int who = argc > 2 ? atoi(argv[2]) : 0;
    int code = argc > 3 ? atoi(argv[3]) : 3;
    int rank, size, len, got = -1, sum = 0;
    char host[MPI_MAX_PROCESSOR_NAME];
    MPI_Init(&argc, &argv);
    MPI_Comm_rank(MPI_COMM_WORLD, &rank);
    MPI_Comm_size(MPI_COMM_WORLD, &size);
    MPI_Get_processor_name(host, &len);
    /* Every rank talks to another, which needs the addresses of all. */
    MPI_Sendrecv(&rank, 1, MPI_INT, (rank + 1) % size, 0, &got, 1, MPI_INT,
                 (rank + size - 1) % size, 0, MPI_COMM_WORLD, MPI_STATUS_IGNORE);
    MPI_Allreduce(&rank, &sum, 1, MPI_INT, MPI_SUM, MPI_COMM_WORLD);
    if (got != (rank + size - 1) % size || sum != size * (size - 1) / 2) {
        printf("rank %d of %d: WRONG ring %d sum %d\n", rank, size, got, sum);
        MPI_Abort(MPI_COMM_WORLD, 99);
    }
    printf("rank %d of %d on %s\n", rank, size, host);
    fflush(stdout);
    if (strcmp(mode, "hello") != 0) {
        MPI_Barrier(MPI_COMM_WORLD);
        if (rank == who) {
            usleep(200000);
            if (strcmp(mode, "abort") == 0)
                MPI_Abort(MPI_COMM_WORLD, code);
            if (strcmp(mode, "segv") == 0)
                raise(SIGSEGV);
            if (strcmp(mode, "exit") == 0)
                exit(code);
        }
        if (strcmp(mode, "sleep") == 0)
            sleep(30);
        MPI_Barrier(MPI_COMM_WORLD);
        printf("rank %d: past the barrier\n", rank);
    }
    MPI_Finalize();
    return 0;
}
