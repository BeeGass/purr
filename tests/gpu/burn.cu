// burn MB BUSY_MS IDLE_MS SECONDS NAME: holds MB of GPU memory and computes in turns. For every
// second in which it computed, prints the time and how many kernels ran. On SIGTERM it says so and
// leaves with status 0, like a program that has saved its state.

#include <chrono>
#include <csignal>
#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <thread>

static volatile sig_atomic_t told_to_stop = 0;

__global__ void work(float *x, int n) {
    int i = (blockIdx.x * blockDim.x + threadIdx.x) % n;
    float v = x[i];
    for (int k = 0; k < 20000; k++)
        v = v * 1.000001f + 0.5f;
    x[i] = v;
}

int main(int argc, char **argv) {
    using clock = std::chrono::steady_clock;
    using ms = std::chrono::duration<double, std::milli>;
    if (argc != 6) {
        fprintf(stderr, "usage: burn MB BUSY_MS IDLE_MS SECONDS NAME\n");
        return 2;
    }
    const size_t bytes = strtoul(argv[1], nullptr, 10) << 20;
    const double busy = atof(argv[2]), idle = atof(argv[3]), length = atof(argv[4]) * 1000;
    const char *name = argv[5];
    signal(SIGTERM, [](int) { told_to_stop = 1; });
    float *x;
    if (cudaError_t e = cudaMalloc(&x, bytes)) {
        printf("%ld %s cannot start: %s\n", time(nullptr), name, cudaGetErrorString(e));
        return 3;
    }
    cudaMemset(x, 0, bytes);
    work<<<1, 1>>>(x, 1);
    cudaDeviceSynchronize();
    if (cudaError_t e = cudaGetLastError()) {
        printf("%ld %s cannot compute: %s\n", time(nullptr), name, cudaGetErrorString(e));
        return 3;
    }
    printf("%ld %s ready\n", time(nullptr), name);
    fflush(stdout);
    const auto start = clock::now();
    auto turn = start;
    time_t second = time(nullptr);
    int kernels = 0;
    while (!told_to_stop && ms(clock::now() - start).count() < length) {
        if (ms(clock::now() - turn).count() < busy) {
            work<<<4096, 256>>>(x, 1 << 20);
            cudaDeviceSynchronize();
            kernels++;
        } else {
            const auto until = clock::now() + ms(idle);
            while (!told_to_stop && clock::now() < until)
                std::this_thread::sleep_for(ms(20));
            turn = clock::now();
        }
        if (time_t now = time(nullptr); now != second) {
            if (kernels > 0)
                printf("%ld %s kernels %d\n", (long)second, name, kernels);
            fflush(stdout);
            kernels = 0;
            second = now;
        }
    }
    printf("%ld %s %s\n", time(nullptr), name, told_to_stop ? "told to stop" : "done");
    return 0;
}
