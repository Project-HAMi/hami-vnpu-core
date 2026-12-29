#define _GNU_SOURCE
#include <assert.h>
#include <dlfcn.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

typedef int (*launch_fn)(void *, uint32_t, void *, void *, void *, size_t, void *, size_t);
extern uint64_t rtAicpuKernelLaunchExWithArgs(unsigned, uint64_t, unsigned, uint64_t, uint64_t, uint64_t, unsigned);
extern uint64_t rtAicpuKernelLaunchWithFlag(uint64_t, unsigned, uint64_t, uint64_t, uint64_t, unsigned);
extern uint64_t rtKernelLaunchWithFlagV2(uint64_t, unsigned, uint64_t, uint64_t, uint64_t, unsigned, uint64_t);
extern uint64_t rtKernelLaunchWithHandleV2(uint64_t, uint64_t, unsigned, uint64_t, uint64_t, uint64_t, uint64_t);
extern uint64_t rtModelExecute(uint64_t, uint64_t, unsigned);
extern int rtsStreamBeginTaskUpdate(void *, void *);
extern int rtsStreamEndTaskUpdate(void *);
extern int fake_begin_task_update(void *, void *);
extern int fake_end_task_update(void *);

static _Thread_local int mode, depth;
static _Thread_local int graph_delegation, replay_error;
static _Thread_local int32_t sync_timeout;
static atomic_int stream_queries;
int fake_stream_queries(void) { return atomic_load(&stream_queries); }
int aclrtStreamGetFlags(void *stream, uint32_t *flags) {
    assert(stream == (void *)0x5678);
    *flags = 0;
    return 0;
}
int aclrtStreamQuery(void *stream, int *status) {
    assert(stream == (void *)0x5678);
    *status = atomic_fetch_add(&stream_queries, 1) == 0 ? 1 : 0;
    return 0;
}
int32_t fake_sync_timeout(void) { return sync_timeout; }
void fake_mode(int value) { mode = value; }
void fake_graph_mode(int delegate, int error) {
    graph_delegation = delegate;
    replay_error = error;
}
int aclmdlRICaptureTaskUpdateBegin(void *stream, void *group) {
    return graph_delegation ? rtsStreamBeginTaskUpdate(stream, group) : fake_begin_task_update(stream, group);
}
int aclmdlRICaptureTaskUpdateEnd(void *stream) {
    return graph_delegation ? rtsStreamEndTaskUpdate(stream) : fake_end_task_update(stream);
}
int aclmdlRIExecute(void *model, int32_t timeout) {
    assert(model == (void *)0x5432);
    sync_timeout = timeout;
    if (graph_delegation) assert(!rtModelExecute((uintptr_t)model, 0, 0));
    return replay_error;
}
int aclmdlRIExecuteAsync(void *model, void *stream) {
    assert(model == (void *)0x5432 && stream == (void *)0x5678);
    if (graph_delegation) assert(!rtModelExecute((uintptr_t)model, (uintptr_t)stream, 0));
    return replay_error;
}
int aclrtLaunchKernelWithHostArgs(void *func, uint32_t blocks, void *stream, void *cfg,
                                void *args, size_t size, void *placeholders, size_t count) {
    assert(func == (void *)0x1234 && blocks == UINT32_C(0xfedcba98));
    assert((stream == NULL || stream == (void *)0x5678) && cfg == (void *)0x9876 && args == (void *)0x4567);
    assert(size == (size_t)UINT64_C(0x100000002) && placeholders == (void *)0x8765);
    assert(count == (size_t)UINT64_C(0x200000003));
    ++depth;
    if (mode) {
        assert(!rtAicpuKernelLaunchExWithArgs(0, 0, 0, 0, 0, (uintptr_t)stream, 0));
        assert(!rtAicpuKernelLaunchWithFlag(0, 0, 0, 0, (uintptr_t)stream, 0));
        assert(!rtKernelLaunchWithFlagV2(0, 0, 0, 0, (uintptr_t)stream, 0, 0));
        assert(!rtKernelLaunchWithHandleV2(0, 0, 0, 0, 0, (uintptr_t)stream, 0));
        assert(!rtModelExecute(0, (uintptr_t)stream, 0));
    }
    if (depth == 1 && mode >= 2) {
        launch_fn entry = (launch_fn)dlsym(RTLD_DEFAULT, "aclrtLaunchKernelWithHostArgs");
        assert(entry);
        if (mode == 2) {
            assert(entry(func, blocks, stream, cfg, args, size, placeholders, count) == -37);
        } else {
            pid_t child = fork(); assert(child >= 0);
            if (child == 0) _exit(entry(func, blocks, stream, cfg, args, size, placeholders, count) == -37 ? 0 : 1);
            int status; assert(waitpid(child, &status, 0) == child);
            assert(WIFEXITED(status) && WEXITSTATUS(status) == 0);
        }
    }
    --depth;
    return -37;
}
