#define _GNU_SOURCE
#include <assert.h>
#include <dirent.h>
#include <dlfcn.h>
#include <errno.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t delivered;

typedef uint64_t (*Free)(uint64_t);
struct ConcurrentCall {
    Free release;
    pthread_barrier_t barrier;
};

struct ConcurrentWorker {
    struct ConcurrentCall *call;
    pid_t tid;
};

static void *concurrent_free(void *argument) {
    struct ConcurrentWorker *worker = argument;
    worker->tid = (pid_t)syscall(SYS_gettid);
    assert(worker->tid > 0);
    struct ConcurrentCall *call = worker->call;
    pthread_barrier_wait(&call->barrier);
    assert(call->release(0) == 73);
    return NULL;
}

static void wait_for_worker_cleanup(pid_t tid) {
    char path[64];
    int length = snprintf(path, sizeof(path), "/proc/self/task/%ld", (long)tid);
    assert(length > 0 && (size_t)length < sizeof(path));
    struct timespec deadline;
    assert(clock_gettime(CLOCK_MONOTONIC, &deadline) == 0);
    deadline.tv_sec++;
    const struct timespec pause = {.tv_nsec = 1000000};
    // pthread_join can return before the kernel removes the worker from procfs.
    // Wait only for our own workers; unexpected SDK threads must still fail below.
    while (access(path, F_OK) == 0) {
        struct timespec now;
        assert(clock_gettime(CLOCK_MONOTONIC, &now) == 0);
        if (now.tv_sec > deadline.tv_sec ||
            (now.tv_sec == deadline.tv_sec && now.tv_nsec >= deadline.tv_nsec)) {
            if (access(path, F_OK) != 0) {
                break;
            }
            fprintf(stderr, "joined worker %ld is still visible in procfs\n", (long)tid);
            assert(0);
        }
        nanosleep(&pause, NULL);
    }
    assert(errno == ENOENT);
}

static void handler(int signal) {
    delivered = signal;
}

typedef int (*Allocate)(void **, size_t, int);
static pthread_barrier_t lookup_start;

static void *provider(void *symbol) {
    Dl_info info;
    assert(symbol && dladdr(symbol, &info));
    return info.dli_fbase;
}

static void *lookup_thread(void *handle) {
    pthread_barrier_wait(&lookup_start);
    Allocate allocate = (Allocate)dlsym(handle, "aclrtMallocAlign32");
    assert(allocate && allocate(NULL, 0, 0) == 42);
    return (void *)allocate;
}

/* LLVM OpenMP forwards its weak tool entry to the next shared object. */
static void check_ompt(const char *tool) {
    void *self = dlsym(RTLD_DEFAULT, "ompt_start_tool");
    void *(*next)(void) = dlsym(RTLD_DEFAULT, "next_ompt_tool");
    assert(self && next);
    dlerror();
    assert(!next() && dlerror());

    void *later = dlopen(tool, RTLD_NOW | RTLD_GLOBAL);
    assert(later);
    void *expected = dlsym(later, "ompt_start_tool");
    assert(expected && expected != self);
    assert(next() == expected && next() == expected);
    assert(dlclose(later) == 0);
}

static void check_lookups(const char *path, const char *other) {
    void *hook = dlsym(RTLD_DEFAULT, "aclrtMallocAlign32");
    assert(hook && dlsym(RTLD_NEXT, "aclrtMallocAlign32") == hook);
    void *acl = dlopen(path, RTLD_LOCAL | RTLD_NOW);
    assert(acl);
    int (*visible)(void) = dlsym(acl, "local_symbol_visible");
    assert(visible && visible());
    dlerror();
    assert(!dlsym(acl, "aclrtMallocCached"));
    assert(dlerror() && !dlerror());
    void *unrelated = dlopen(other, RTLD_LOCAL | RTLD_NOW);
    assert(unrelated);
    void *foreign = dlsym(unrelated, "aclrtMallocAlign32");
    assert(provider(foreign) != provider(hook));
    assert(dlclose(unrelated) == 0);
    void *isolated = dlmopen(LM_ID_NEWLM, path, RTLD_LOCAL | RTLD_NOW);
    assert(isolated);
    foreign = dlsym(isolated, "aclrtMallocAlign32");
    assert(!dlerror() && provider(foreign) != provider(hook));
    assert(dlclose(isolated) == 0);

    pthread_t workers[8];
    assert(pthread_barrier_init(&lookup_start, NULL, 8) == 0);
    for (int i = 0; i < 8; ++i)
        assert(pthread_create(&workers[i], NULL, lookup_thread, acl) == 0);
    int managed = getenv("NPU_GLOBAL_SHM_PATH") != NULL;
    void *resolved = NULL;
    for (int i = 0; i < 8; ++i) {
        void *result = NULL;
        assert(pthread_join(workers[i], &result) == 0);
        assert((provider(result) == provider(hook)) == managed);
        assert(!resolved || result == resolved);
        resolved = result;
    }
    assert(pthread_barrier_destroy(&lookup_start) == 0);
    assert(dlclose(acl) == 0);
    if (managed)
        assert(((Allocate)resolved)(NULL, 0, 0) == 42);
}

static void check_passive(void) {
    DIR *tasks = opendir("/proc/self/task");
    assert(tasks != NULL);
    unsigned count = 0;
    struct dirent *entry;
    while ((entry = readdir(tasks)) != NULL) {
        if (entry->d_name[0] != '.') {
            count++;
        }
    }
    closedir(tasks);
    assert(count == 1);

    struct sigaction action = {0}, observed = {0};
    action.sa_handler = handler;
    sigemptyset(&action.sa_mask);
    assert(sigaction(SIGUSR1, &action, NULL) == 0);
    assert(sigaction(SIGUSR1, NULL, &observed) == 0);
    assert(observed.sa_handler == handler);
    assert(raise(SIGUSR1) == 0);
    assert(delivered == SIGUSR1);
}

int main(int argc, char **argv) {
    assert(argc >= 2);
    check_passive();
    if (strcmp(argv[1], "idle") == 0) {
        return 0;
    }
    if (strcmp(argv[1], "ompt") == 0) {
        assert(argc == 3);
        check_ompt(argv[2]);
        return 0;
    }
    if (strcmp(argv[1], "lookups") == 0) {
        assert(argc == 4);
        check_lookups(argv[2], argv[3]);
        return 0;
    }
    Free release = (Free)dlsym(RTLD_DEFAULT, "rtFree");
    assert(release != NULL);
    // A configured process must exit here if its required backend is missing.
    assert(release(0) == UINT64_MAX);
    if (strcmp(argv[1], "missing") == 0) {
        return 0;
    }
    assert(argc == 4);
    int visibility = strcmp(argv[2], "global") == 0 ? RTLD_GLOBAL : RTLD_LOCAL;
    void *backend = dlopen(argv[3], RTLD_NOW | visibility);
    if (backend == NULL) {
        fprintf(stderr, "%s\n", dlerror());
        return 1;
    }
    // A previous failed lookup must not poison subsequent hook calls.
    // Race first resolution so losing cache publishers also release their references.
    struct ConcurrentCall call = {.release = release};
    pthread_t threads[8];
    struct ConcurrentWorker workers[8];
    assert(pthread_barrier_init(&call.barrier, NULL, 8) == 0);
    for (unsigned index = 0; index < 8; index++) {
        workers[index].call = &call;
        assert(pthread_create(&threads[index], NULL, concurrent_free, &workers[index]) == 0);
    }
    for (unsigned index = 0; index < 8; index++) {
        assert(pthread_join(threads[index], NULL) == 0);
        wait_for_worker_cleanup(workers[index].tid);
    }
    assert(pthread_barrier_destroy(&call.barrier) == 0);
    assert(release(0) == 73);
    typedef uint64_t (*Malloc)(uint64_t, uint64_t, uint32_t, uint16_t);
    Malloc allocate = (Malloc)dlsym(RTLD_DEFAULT, "rtMalloc");
    assert(allocate != NULL);
    uint64_t address = 0;
    assert(allocate((uint64_t)(uintptr_t)&address, 4096, 0, 0) == 0);
    assert(address == 0x1234);
    check_passive();
    // Cached addresses must survive the application's release of its SDK handle.
    assert(dlclose(backend) == 0);
    assert(release(0) == 73);
    return 0;
}
