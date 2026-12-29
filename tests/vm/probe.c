/*
 * Small helpers for the test VM's self-test.
 *
 *   purr-probe deny-chardev CGROUP_DIR MAJOR MINOR
 *       Attach a BPF_PROG_TYPE_CGROUP_DEVICE program to the cgroup that denies
 *       one character device and allows every other device.
 *   purr-probe hog MIB
 *       Allocate and touch MIB mebibytes.
 *   purr-probe fork COUNT
 *       Try to have COUNT children alive at once and print how many started.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/bpf.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#define INSN(c, d, s, o, i) \
    ((struct bpf_insn){.code = (c), .dst_reg = (d), .src_reg = (s), .off = (o), .imm = (i)})
#define LOAD_CTX(reg, field) \
    INSN(BPF_LDX | BPF_MEM | BPF_W, reg, BPF_REG_1, offsetof(struct bpf_cgroup_dev_ctx, field), 0)

static int deny_chardev(const char *cgroup, int major, int minor)
{
    const struct bpf_insn prog[] = {
        LOAD_CTX(BPF_REG_2, access_type),
        LOAD_CTX(BPF_REG_3, major),
        LOAD_CTX(BPF_REG_4, minor),
        INSN(BPF_ALU64 | BPF_AND | BPF_K, BPF_REG_2, 0, 0, 0xffff),
        INSN(BPF_ALU64 | BPF_MOV | BPF_K, BPF_REG_0, 0, 0, 1),
        INSN(BPF_JMP | BPF_JNE | BPF_K, BPF_REG_2, 0, 3, BPF_DEVCG_DEV_CHAR),
        INSN(BPF_JMP | BPF_JNE | BPF_K, BPF_REG_3, 0, 2, major),
        INSN(BPF_JMP | BPF_JNE | BPF_K, BPF_REG_4, 0, 1, minor),
        INSN(BPF_ALU64 | BPF_MOV | BPF_K, BPF_REG_0, 0, 0, 0),
        INSN(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
    };
    char log[4096] = "";
    union bpf_attr attr;

    memset(&attr, 0, sizeof attr);
    attr.prog_type = BPF_PROG_TYPE_CGROUP_DEVICE;
    attr.expected_attach_type = BPF_CGROUP_DEVICE;
    attr.insns = (uintptr_t)prog;
    attr.insn_cnt = sizeof prog / sizeof prog[0];
    attr.license = (uintptr_t)"GPL";
    attr.log_buf = (uintptr_t)log;
    attr.log_size = sizeof log;
    attr.log_level = 1;
    int prog_fd = (int)syscall(SYS_bpf, BPF_PROG_LOAD, &attr, sizeof attr);
    if (prog_fd < 0) {
        fprintf(stderr, "BPF_PROG_LOAD: %s\n%s", strerror(errno), log);
        return 1;
    }

    int cgroup_fd = open(cgroup, O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    if (cgroup_fd < 0) {
        perror(cgroup);
        return 1;
    }

    memset(&attr, 0, sizeof attr);
    attr.target_fd = (uint32_t)cgroup_fd;
    attr.attach_bpf_fd = (uint32_t)prog_fd;
    attr.attach_type = BPF_CGROUP_DEVICE;
    attr.attach_flags = BPF_F_ALLOW_MULTI;
    if (syscall(SYS_bpf, BPF_PROG_ATTACH, &attr, sizeof attr) < 0) {
        perror("BPF_PROG_ATTACH");
        return 1;
    }
    return 0;
}

static int hog(long mib)
{
    for (long i = 0; i < mib; i++) {
        volatile char *block = malloc(1 << 20);
        if (!block) {
            perror("malloc");
            return 1;
        }
        for (size_t page = 0; page < 1 << 20; page += 4096)
            block[page] = 1;
    }
    return 0;
}

static int fork_many(int count)
{
    pid_t *children = calloc((size_t)count, sizeof *children);
    int started = 0;

    if (!children)
        return 1;
    while (started < count) {
        pid_t pid = fork();
        if (pid < 0)
            break;
        if (pid == 0) {
            pause();
            _exit(0);
        }
        children[started++] = pid;
    }
    printf("%d\n", started);
    for (int i = 0; i < started; i++) {
        kill(children[i], SIGKILL);
        waitpid(children[i], NULL, 0);
    }
    free(children);
    return 0;
}

int main(int argc, char **argv)
{
    if (argc == 5 && strcmp(argv[1], "deny-chardev") == 0)
        return deny_chardev(argv[2], atoi(argv[3]), atoi(argv[4]));
    if (argc == 3 && strcmp(argv[1], "hog") == 0)
        return hog(atol(argv[2]));
    if (argc == 3 && strcmp(argv[1], "fork") == 0 && atoi(argv[2]) > 0)
        return fork_many(atoi(argv[2]));
    fprintf(stderr, "usage: purr-probe deny-chardev DIR MAJOR MINOR | hog MIB | fork COUNT\n");
    return 2;
}
