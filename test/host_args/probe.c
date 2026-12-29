#define _GNU_SOURCE
#include <assert.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

typedef int (*launch_fn)(void *, uint32_t, void *, void *, void *, size_t, void *, size_t);
static launch_fn launch;
static void (*capture)(unsigned, int);
static void (*mode)(int);
static int (*select_device)(int);
static _Atomic uint64_t *tokens;
static atomic_int started, completed, stop_heartbeats;
static void call_stream(void *stream) {
    assert(launch((void *)0x1234, UINT32_C(0xfedcba98), stream,
                  (void *)0x9876, (void *)0x4567, (size_t)UINT64_C(0x100000002),
                  (void *)0x8765, (size_t)UINT64_C(0x200000003)) == -37);
}
static void call(void) { call_stream((void *)0x5678); }
static void *parallel(void *arg) {
    assert(!select_device((int)(intptr_t)arg)); mode(1);
    for (int i = 0; i < 100; ++i) call();
    return NULL;
}
static void *blocked(void *arg) {
    (void)arg; atomic_store(&started, 1); call(); atomic_store(&completed, 1); return NULL;
}
static void *resume_batch(void *arg) {
    usleep(100000);
    atomic_store((_Atomic uint32_t *)arg, 1);
    return NULL;
}
static void refresh_heartbeat(unsigned char *shm) {
    struct timespec now;
    assert(!clock_gettime(CLOCK_MONOTONIC, &now));
    atomic_store((_Atomic uint64_t *)(shm + 6208),
                 (uint64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000);
}
static void *heartbeat_loop(void *arg) {
    unsigned char **domains = arg;
    while (!atomic_load(&stop_heartbeats)) {
        refresh_heartbeat(domains[0]);
        refresh_heartbeat(domains[1]);
        usleep(100000);
    }
    return NULL;
}
static unsigned char *domain(const char *base, int physical) {
    char *device_path = NULL;
    assert(asprintf(&device_path, "%s.device-%d", base, physical) > 0);
    int fd = open(device_path, O_CREAT | O_RDWR | O_TRUNC, 0600);
    free(device_path);
    assert(fd >= 0 && !ftruncate(fd, 6768));
    unsigned char *shm = mmap(NULL, 6768, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    assert(shm != MAP_FAILED); close(fd);
    atomic_store((_Atomic uint64_t *)(shm + 16), 100); // configured compute limit
    atomic_store((_Atomic int32_t *)(shm + 6200), getppid()); // live manager owner
    atomic_store((_Atomic uint32_t *)(shm + 6204), 1); // published lease generation
    refresh_heartbeat(shm);
    atomic_store((_Atomic uint32_t *)(shm + 6220), 1); // initialized
    atomic_store((_Atomic uint32_t *)(shm + 28), 1); // dynamic policy
    atomic_store((_Atomic uint64_t *)(shm + 32), 1); // batch
    atomic_store((_Atomic uint64_t *)(shm + 40), (UINT64_C(1) << 21) | 10000); // batch-tagged balance
    return shm;
}
int main(int argc, char **argv) {
    assert(argc == 2);
    void *acl = dlopen("libascendcl.so", RTLD_NOW | (!strcmp(argv[1], "local") ? RTLD_LOCAL : RTLD_GLOBAL));
    assert(acl);
    mode = dlsym(acl, "fake_mode"); capture = dlsym(acl, "fake_capture");
    select_device = dlsym(RTLD_DEFAULT, "rtSetDevice");
    launch = dlsym(RTLD_DEFAULT, "aclrtLaunchKernelWithHostArgs");
    assert(mode && capture && select_device && launch && (void *)launch != dlsym(acl, "aclrtLaunchKernelWithHostArgs"));
    // Current production layout: legacy prefix (6224 bytes) plus overdraft fields.
    const char *base = getenv("NPU_LOCAL_SHM_PATH");
    assert(base);
    unsigned char *shm = domain(base, 0), *shm_one = domain(base, 1);
    unsigned char *domains[] = {shm, shm_one};
    pthread_t heartbeat;
    assert(!pthread_create(&heartbeat, NULL, heartbeat_loop, domains));

    tokens = (_Atomic uint64_t *)(shm + 40);
    _Atomic uint64_t *tokens_one = (_Atomic uint64_t *)(shm_one + 40);
    // Capture must return even with STATE_IDLE, without initializing a worker.
    capture(1, 0); mode(2); call();
    assert(atomic_load(tokens) == ((UINT64_C(1) << 21) | 10000) && atomic_load((_Atomic uint32_t *)(shm + 48)) == 0);
    atomic_store((_Atomic uint32_t *)(shm + 24), 1); // STATE_RUNNING
    atomic_store((_Atomic uint32_t *)(shm_one + 24), 1);
    capture(0, 0);
    int (*update_begin)(void *, void *) = dlsym(RTLD_DEFAULT, "rtsStreamBeginTaskUpdate");
    int (*update_end)(void *) = dlsym(RTLD_DEFAULT, "rtsStreamEndTaskUpdate");
    void (*update_errors)(int, int) = dlsym(acl, "fake_update_errors");
    uint64_t (*legacy)(uint64_t, uint64_t, uint32_t, uint64_t, uint64_t, uint64_t, uint64_t) =
        dlsym(RTLD_DEFAULT, "rtKernelLaunchWithHandleV2");
    assert(update_begin && update_end && update_errors && legacy);
    uint64_t before = atomic_load(tokens);
    mode(1);
    assert(!update_begin((void *)0x5678, (void *)0xabcd));
    call();
    assert(!legacy(0, 0, 0, 0, 0, 0x5678, 0));
    assert(atomic_load(tokens) == before);
    update_errors(0, -53);
    assert(update_end((void *)0x5678) == -53);
    call();
    assert(atomic_load(tokens) == before - 1);
    update_errors(0, 0);
    assert(!update_end((void *)0x5678));
    call();
    assert(atomic_load(tokens) == before - 2);
    update_errors(-17, 0);
    assert(update_begin((void *)0x5678, (void *)0xabcd) == -17);
    call();
    assert(atomic_load(tokens) == before - 3);
    update_errors(0, 0);
    int (*acl_update_begin)(void *, void *) = dlsym(RTLD_DEFAULT, "aclmdlRICaptureTaskUpdateBegin");
    int (*acl_update_end)(void *) = dlsym(RTLD_DEFAULT, "aclmdlRICaptureTaskUpdateEnd");
    int (*acl_replay_sync)(void *, int32_t) = dlsym(RTLD_DEFAULT, "aclmdlRIExecute");
    int (*acl_replay)(void *, void *) = dlsym(RTLD_DEFAULT, "aclmdlRIExecuteAsync");
    void (*graph_mode)(int, int) = dlsym(acl, "fake_graph_mode");
    int32_t (*sync_timeout)(void) = dlsym(acl, "fake_sync_timeout");
    assert(acl_update_begin && acl_update_end && acl_replay_sync && acl_replay && graph_mode && sync_timeout);
    assert((void *)acl_update_begin != dlsym(acl, "aclmdlRICaptureTaskUpdateBegin"));
    assert((void *)acl_update_end != dlsym(acl, "aclmdlRICaptureTaskUpdateEnd"));
    assert((void *)acl_replay_sync != dlsym(acl, "aclmdlRIExecute"));
    assert((void *)acl_replay != dlsym(acl, "aclmdlRIExecuteAsync"));
    for (int delegation = 0; delegation <= 1; ++delegation) {
        graph_mode(delegation, 0);
        before = atomic_load(tokens);
        assert(!acl_update_begin((void *)0x5678, (void *)0xabcd));
        call();
        assert(!legacy(0, 0, 0, 0, 0, 0x5678, 0));
        assert(atomic_load(tokens) == before);
        assert(!acl_update_end((void *)0x5678));
        assert(!acl_replay_sync((void *)0x5432, -1));
        assert(sync_timeout() == -1);
        assert(atomic_load(tokens) == before - 1);
        assert(!acl_replay((void *)0x5432, (void *)0x5678));
        assert(atomic_load(tokens) == before - 2);
        graph_mode(delegation, -61);
        assert(acl_replay_sync((void *)0x5432, 1234) == -61);
        assert(sync_timeout() > 0 && sync_timeout() <= 1234);
        assert(atomic_load(tokens) == before - 3);
        assert(acl_replay((void *)0x5432, (void *)0x5678) == -61);
        assert(atomic_load(tokens) == before - 4);
    }
    before = atomic_load(tokens);
    int32_t previous = sync_timeout();
    _Atomic uint32_t *state = (_Atomic uint32_t *)(shm + 24);
    atomic_store(state, 0);
    assert(acl_replay_sync((void *)0x5432, 10) == 107019);
    assert(sync_timeout() == previous && atomic_load(tokens) == before);
    pthread_t resume;
    assert(!pthread_create(&resume, NULL, resume_batch, state));
    assert(acl_replay_sync((void *)0x5432, 1000) == -61);
    assert(!pthread_join(resume, NULL));
    assert(sync_timeout() > 0 && sync_timeout() < 1000 && atomic_load(tokens) == before - 1);
    for (int delegation = 0; delegation <= 2; ++delegation) {
        mode(delegation); uint64_t before = atomic_load(tokens); call(); call();
        assert(atomic_load(tokens) == before - 2);
    }
    capture(1, -19); // A failed status query must not bypass admission.
    before = atomic_load(tokens); call(); assert(atomic_load(tokens) == before - 1);
    capture(0, 0); mode(0);
    // A graph replay outside HostArgs still consumes its own token.
    uint64_t (*replay)(uint64_t, uint64_t, unsigned) = dlsym(RTLD_DEFAULT, "rtModelExecute");
    before = atomic_load(tokens); assert(!replay(0, 0x5678, 0)); assert(atomic_load(tokens) == before - 1);
    assert(!select_device(1));
    int (*queries)(void) = dlsym(acl, "fake_stream_queries");
    assert(queries && !queries());
    assert(!legacy(0, 0, 0, 0, 0, 0x8765, 0));
    graph_mode(1, 0);
    assert(!acl_replay((void *)0x5432, (void *)0x5678));
    assert(atomic_load(tokens_one) == ((UINT64_C(1) << 21) | 9998));
    _Atomic uint32_t *state_one = (_Atomic uint32_t *)(shm_one + 24);
    _Atomic uint32_t *reported_one = (_Atomic uint32_t *)(shm_one + 52);
    atomic_store(state_one, 2);
    for (int i = 0; i < 2000 && !atomic_load(reported_one); ++i) usleep(1000);
    assert(atomic_load(reported_one) == 1 && queries() == 2);
    atomic_store(state_one, 0);
    atomic_store((_Atomic uint64_t *)(shm_one + 32), 2);
    atomic_store(tokens_one, (UINT64_C(2) << 21) | 10000);
    atomic_store((_Atomic uint32_t *)(shm_one + 48), 0);
    atomic_store(reported_one, 0);
    atomic_store(state_one, 1);

    // Default and unrecorded streams use the native current card/context.
    // Delegated legacy launches must not charge either card a second time.
    for (int device = 1; device >= 0; --device) {
        assert(!select_device(device)); mode(1);
        uint64_t before_zero = atomic_load(tokens), before_one = atomic_load(tokens_one);
        call(); call_stream(NULL);
        assert(atomic_load(tokens) == before_zero - (device == 0 ? 2 : 0));
        assert(atomic_load(tokens_one) == before_one - (device == 1 ? 2 : 0));
    }
    // Exercise admission after the original three-second lease would expire.
    struct timespec delay = {3, 200000000};
    assert(!nanosleep(&delay, NULL));
    assert(atomic_load((_Atomic uint32_t *)(shm + 6204)) == 1);
    assert(atomic_load((_Atomic uint32_t *)(shm_one + 6204)) == 1);
    pthread_t threads[4]; before = atomic_load(tokens);
    for (int i = 0; i < 4; ++i) assert(!pthread_create(&threads[i], NULL, parallel, NULL));
    for (int i = 0; i < 4; ++i) assert(!pthread_join(threads[i], NULL));
    assert(atomic_load(tokens) == before - 400);
    before = atomic_load(tokens); uint64_t before_one = atomic_load(tokens_one);
    assert(!pthread_create(&threads[0], NULL, parallel, NULL));
    assert(!pthread_create(&threads[1], NULL, parallel, (void *)(intptr_t)1));
    for (int i = 0; i < 2; ++i) assert(!pthread_join(threads[i], NULL));
    assert(atomic_load(tokens) == before - 100 && atomic_load(tokens_one) == before_one - 100);
    mode(3); before = atomic_load(tokens); call(); assert(atomic_load(tokens) == before - 2);
    mode(0); atomic_store(tokens, UINT64_C(1) << 21);
    assert(!pthread_create(&threads[0], NULL, blocked, NULL));
    while (!atomic_load(&started)) usleep(1000);
    usleep(50000); assert(!atomic_load(&completed));
    atomic_store(tokens, (UINT64_C(1) << 21) | 1);
    assert(!pthread_join(threads[0], NULL)); assert(atomic_load(&completed) && atomic_load(tokens) == (UINT64_C(1) << 21));
    // Releasing the application's ACL handle must not invalidate the cached launch.
    mode(0); capture(1, 0);
    assert(dlclose(acl) == 0);
    call();
    atomic_store(&stop_heartbeats, 1);
    assert(!pthread_join(heartbeat, NULL));
    printf("PASS %s: ABI, capture, graph task updates, errors, nested delegation, replay, per-card streams, threads, fork, quota wait, SDK lifetime\n", argv[1]);
    return 0;
}
