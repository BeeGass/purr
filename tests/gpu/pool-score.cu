// A persistent CUDA application speaking the same bounded request protocol as
// crates/purr/examples/pool_score.rs. One allocation, one device, one stream.
// All request-dependent device allocations are cleared and read back in full.
#include <cuda_runtime.h>
#include <algorithm>
#include <array>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

using Sum = unsigned long long;
constexpr size_t capacity = 256u << 10;

static void checked(cudaError_t e) {
    if (e != cudaSuccess) {
        std::fprintf(stderr, "pool-score: %s\n", cudaGetErrorString(e));
        std::exit(2);
    }
}

__global__ void score(const unsigned char* values, const unsigned short* weights, Sum* total) {
    Sum sum = 0;
    for (size_t i = blockIdx.x * blockDim.x + threadIdx.x; i < capacity;
         i += blockDim.x * gridDim.x)
        sum += Sum(values[i]) * weights[i];
    atomicAdd(total, sum);
}

int main() {
    const char* visible = std::getenv("CUDA_VISIBLE_DEVICES");
    if (!visible || !*visible) {
        std::fprintf(stderr, "pool-score: supply a GPU allocation\n");
        return 2;
    }
    checked(cudaSetDevice(0));
    std::vector<unsigned char> arena(capacity);
    std::vector<unsigned short> weights(capacity);
    for (size_t i = 0; i < capacity; ++i) weights[i] = 1 + i % 251;
    unsigned char* values = nullptr;
    unsigned short* model = nullptr;
    Sum* total = nullptr;
    checked(cudaMalloc(&model, capacity * sizeof(*model)));
    checked(cudaMalloc(&values, capacity));
    checked(cudaMalloc(&total, sizeof(*total)));
    checked(cudaMemcpy(model, weights.data(), capacity * sizeof(*model), cudaMemcpyHostToDevice));

    auto clear = [&]() {
        checked(cudaMemset(values, 0, capacity));
        checked(cudaMemset(total, 0, sizeof(*total)));
        checked(cudaDeviceSynchronize());
        checked(cudaMemcpy(arena.data(), values, capacity, cudaMemcpyDeviceToHost));
        Sum observed = 1;
        checked(cudaMemcpy(&observed, total, sizeof(observed), cudaMemcpyDeviceToHost));
        if (observed || std::any_of(arena.begin(), arena.end(), [](unsigned char b) {return b != 0;}))
            std::exit(3);
    };
    auto run = [&]() {
        score<<<64, 256>>>(values, model, total);
        checked(cudaGetLastError());
        checked(cudaDeviceSynchronize());
    };
    clear();
    run();
    clear();
    std::puts("READY 1");
    std::fflush(stdout);

    Sum pending = 0;
    std::array<char, 160> header{};
    while (std::fgets(header.data(), header.size(), stdin)) {
        Sum id = 0;
        size_t length = 0;
        char nonce[33] = {};
        if (!pending && std::sscanf(header.data(), "CALL %llu %zu", &id, &length) == 2
            && id && length <= capacity) {
            if (std::fread(arena.data(), 1, length, stdin) != length) return 2;
            checked(cudaMemcpy(values, arena.data(), length, cudaMemcpyHostToDevice));
            run();
            Sum result = 0;
            checked(cudaMemcpy(&result, total, sizeof(result), cudaMemcpyDeviceToHost));
            char text[32];
            int size = std::snprintf(text, sizeof(text), "%llu", result);
            std::printf("RESULT %llu 0 %d\n%s", id, size, text);
            pending = id;
        } else if (pending && std::sscanf(header.data(), "RESET %llu %32[0-9a-f]", &id, nonce) == 2
                   && id == pending && std::strlen(nonce) == 32) {
            clear();
            pending = 0;
            std::printf("CLEAN %llu %s\n", id, nonce);
        } else {
            return 2;
        }
        std::fflush(stdout);
    }
    clear();
    checked(cudaFree(total));
    checked(cudaFree(values));
    checked(cudaFree(model));
    return 0;
}
