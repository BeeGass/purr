/* Synthetic NVML ABI for the disposable mig-layout guest. No vendor library. */
#include <stdint.h>
#include <stdio.h>
#include <unistd.h>

struct memory { uint64_t total, free, used; };
static int present(const char *path) { return access(path, F_OK) == 0; }

int nvmlInit_v2(void) { return present("/.vmctl") ? 0 : 3; }
int nvmlShutdown(void) { return 0; }
int nvmlDeviceGetCount_v2(unsigned *n) { *n = 1; return 0; }
int nvmlDeviceGetHandleByIndex_v2(unsigned index, void **out) {
    if (index != 0) return 6;
    *out = (void *)(uintptr_t)1;
    return 0;
}
int nvmlDeviceGetMinorNumber(void *d, unsigned *out) { (void)d; *out = 0; return 0; }
int nvmlDeviceGetIndex(void *d, unsigned *out) { (void)d; *out = 2; return 0; }
int nvmlDeviceGetMemoryInfo(void *d, struct memory *out) {
    (void)d;
    *out = (struct memory){5ULL << 30, 5ULL << 30, 0};
    return 0;
}
int nvmlDeviceGetComputeRunningProcesses_v3(void *d, unsigned *n, void *p) {
    (void)d; (void)p; *n = (unsigned)present("/root/fixture/busy"); return 0;
}
int nvmlDeviceGetGraphicsRunningProcesses_v3(void *d, unsigned *n, void *p) {
    (void)d; (void)p; *n = 0; return 0;
}
int nvmlDeviceGetMigMode(void *d, unsigned *current, unsigned *pending) {
    (void)d; *current = 1; *pending = !present("/root/fixture/pending"); return 0;
}
int nvmlDeviceGetMaxMigDeviceCount(void *d, unsigned *n) {
    (void)d; *n = 3; return 0;
}
int nvmlDeviceGetMigDeviceHandleByIndex(void *parent, unsigned index, void **out) {
    (void)parent;
    if (index > 1 || (index == 0 && !present("/root/fixture/ci"))) return 6;
    if (index == 1 && present("/root/fixture/empty")) return 6;
    *out = (void *)(uintptr_t)(7 + index);
    return 0;
}
int nvmlDeviceGetGpuInstanceId(void *d, unsigned *out) {
    *out = (unsigned)(uintptr_t)d; return 0;
}
int nvmlDeviceGetComputeInstanceId(void *d, unsigned *out) {
    (void)d; *out = 0; return 0;
}
int nvmlDeviceGetUUID(void *d, char *out, unsigned len) {
    unsigned id = (unsigned)(uintptr_t)d;
    snprintf(out, len, "%s-00000000-0000-0000-0000-%012x", id == 1 ? "GPU" : "MIG", id);
    return 0;
}
int nvmlDeviceGetName(void *d, char *out, unsigned len) {
    (void)d; snprintf(out, len, "Synthetic MIG 1g.5gb"); return 0;
}
