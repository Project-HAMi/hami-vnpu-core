#define _GNU_SOURCE
#include <assert.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#include "runtime_paths.h"

#define MIB (UINT64_C(1024) * 1024)
extern uint64_t rtMemGetInfoEx(uint64_t, size_t *, size_t *);
extern int rtMemAlloc(void **, size_t, unsigned, unsigned, void *);
extern int rtsMalloc(void **, size_t, unsigned, unsigned, void *);
extern int rtDvppMalloc(void **, size_t, uint16_t);
extern int rtDvppFree(void *);
extern int rtFree(void *);
extern int rtsFree(void *);
extern int rtFreeWithDevSync(void *);
extern int rtsMemMallocPhysical(void **, size_t, unsigned, void *);
extern int rtsMemFreePhysical(void **);
extern void fake_runtime_alias(int);
extern int aclrtGetMemInfo(int, size_t *, size_t *);
extern int aclrtMalloc(void **, size_t, int);
extern int aclrtMallocAlign32(void **, size_t, int);
extern int aclrtMallocCached(void **, size_t, int);
extern int aclrtMallocWithCfg(void **, size_t, int, void *);
extern int aclrtMallocForTaskScheduler(void **, size_t, int, void *);
extern int aclrtMallocPhysical(void **, size_t, const void *, uint64_t);
extern int aclrtFree(void *);
extern int aclrtFreeWithDevSync(void *);
extern int aclrtFreePhysical(void *);
extern int aclrtMemRetainAllocationHandle(void *, void **);
extern unsigned fake_allocations(void);
extern unsigned fake_releases(void);
extern void *fake_last_acl_release(void);
extern void fake_address(uintptr_t);
extern void fake_page_size(uint32_t);
extern void fake_scratch_output(void **);
extern void fake_fail_alloc(int);
extern void fake_fail_free(int);
extern void fake_physical_alias(int);
extern unsigned fake_queries(void);
extern unsigned fake_device_queries(void);
extern uint64_t fake_last_kind(void);

static void domain(const char *base, int physical, uint64_t quota, uint64_t used) {
    char *path = NULL;
    assert(asprintf(&path, "%s.device-%d", base, physical) > 0);
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    free(path);
    assert(fd >= 0 && !ftruncate(fd, 6768));
    unsigned char *shm = mmap(NULL, 6768, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    assert(shm != MAP_FAILED);
    close(fd);
    if (getenv("FAKE_COLD_QUERY")) {
        /* Leave publication to the real in-process supervisor. */
        assert(!munmap(shm, 6768));
        return;
    }
    atomic_store((_Atomic uint64_t *)(shm + 0), quota);
    const char *compute = getenv("NPU_COMPUTE_LIMIT");
    atomic_store((_Atomic uint64_t *)(shm + 16), compute ? strtoull(compute, NULL, 10) : 1);
    atomic_store((_Atomic int32_t *)(shm + 1080), getpid());
    atomic_store((_Atomic uint64_t *)(shm + 1088), used);
    atomic_store((_Atomic uint32_t *)(shm + 1152), 1);
    /* Publish a synthetic lease for the immediate query. */
    atomic_store((_Atomic int32_t *)(shm + 6200), getppid());
    atomic_store((_Atomic uint32_t *)(shm + 6204), 1);
    struct timespec now;
    assert(!clock_gettime(CLOCK_MONOTONIC, &now));
    atomic_store((_Atomic uint64_t *)(shm + 6208),
                 (uint64_t)now.tv_sec * 1000000 + now.tv_nsec / 1000);
    const char *policy = getenv("NPU_SCHED_POLICY");
    int spatial = policy && !strcmp(policy, "spatial");
    atomic_store((_Atomic int32_t *)(shm + 6216), spatial ? -1 : 0);
    atomic_store((_Atomic uint32_t *)(shm + 28), spatial ? 4 : 1);
    atomic_store((_Atomic uint32_t *)(shm + 6220), 1);
    assert(!munmap(shm, 6768));
}

static void assert_supervisor_published(const char *base) {
    char *path = NULL;
    assert(asprintf(&path, "%s.device-7", base) > 0);
    int fd = open(path, O_RDONLY);
    free(path);
    assert(fd >= 0);
    unsigned char *shm = mmap(NULL, 6768, PROT_READ, MAP_SHARED, fd, 0);
    assert(shm != MAP_FAILED);
    close(fd);
    /* Prove that the query waited for publication, rather than falling back. */
    assert(atomic_load((_Atomic uint32_t *)(shm + 6220)) == 1);
    assert(atomic_load((_Atomic int32_t *)(shm + 6200)) == getpid());
    assert(atomic_load((_Atomic uint64_t *)(shm + 0)) == 0);
    assert(!munmap(shm, 6768));
}

static void expect_bytes(size_t bytes) {
    size_t free = 0, total = 0;
    assert(aclrtGetMemInfo(1, &free, &total) == 0);
    assert(free == bytes && total == 4096 * MIB);
}

static void expect_free(size_t mib) {
    expect_bytes(mib * MIB);
}

static void test_runtime(const char *mode) {
    void *p = NULL, *q = NULL;
    fake_page_size(2 * MIB);
    if (!strcmp(mode, "runtime-rts")) {
        for (unsigned alias = 0; alias < 2; ++alias) {
            fake_runtime_alias(alias);
            unsigned allocs = fake_runtime_calls(FAKE_RT_MEM_ALLOC);
            assert(rtsMalloc(&p, 64 * MIB, 0, 0, NULL) == 0);
            assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == allocs + alias);
            expect_free(3904);
            unsigned frees = fake_runtime_calls(FAKE_RT_FREE);
            assert(rtsFree(p) == 0);
            assert(fake_runtime_calls(FAKE_RT_FREE) == frees + alias);
            expect_free(3968);
        }
    } else if (!strcmp(mode, "runtime-pages")) {
        assert(rtMemAlloc(&p, 3 * MIB, 0, 0, NULL) == 0);
        expect_free(3964);
        assert(rtFree(p) == 0);
        fake_page_size(0);
        assert(rtMemAlloc(&p, 3 * MIB, 0, 0, NULL) == 0);
        expect_free(3965);
        assert(rtFree(p) == 0);
    } else if (!strcmp(mode, "runtime-shared")) {
        assert(aclrtMallocAlign32(&p, 4094 * MIB, 0) == 0);
        fake_page_size(4096);
        fake_address(8192 * MIB);
        assert(rtMemAlloc(&q, 4096, 2, 0, NULL) == 0);
        void *tail = NULL;
        fake_address(8194 * MIB);
        assert(rtsMalloc(&tail, 4096, 2, 0, NULL) == 207001 && !tail);
        assert(fake_releases() == 1);
        fake_address(8192 * MIB + 4096);
        assert(rtsMalloc(&tail, 4096, 2, 0, NULL) == 0);
        assert(rtFree(q) == 0);
        assert(aclrtFree(p) == 0);
        expect_free(3966);
        assert(rtsFree(tail) == 0);
    } else if (!strcmp(mode, "runtime-dvpp")) {
        assert(rtDvppMalloc(&p, 4128, 0) == 0);
        assert(rtMemAlloc(&q, 4128, 0, 1, NULL) == 0);
        expect_bytes(3968 * MIB - 16384);
        assert(rtDvppFree(p) == 0);
        assert(rtFree(q) == 0);
    } else if (!strcmp(mode, "runtime-sync-free")) {
        for (unsigned alias = 0; alias < 2; ++alias) {
            fake_runtime_alias(alias);
            assert(rtMemAlloc(&p, 64 * MIB, 0, 0, NULL) == 0);
            unsigned frees = fake_runtime_calls(FAKE_RT_FREE);
            fake_fail_free(123);
            assert(rtFreeWithDevSync(p) == 123);
            assert(fake_runtime_calls(FAKE_RT_FREE) == frees + alias);
            expect_free(3904);
            assert(rtFreeWithDevSync(p) == 0);
            assert(fake_runtime_calls(FAKE_RT_FREE) == frees + 2 * alias);
            expect_free(3968);
        }
    } else {
        assert(!strcmp(mode, "runtime-physical-free"));
        assert(rtsMemFreePhysical(NULL) == 107000);
        for (unsigned alias = 0; alias < 2; ++alias) {
            fake_runtime_alias(alias);
            assert(rtsMemMallocPhysical(&p, 128 * MIB, 0x1001, NULL) == 0);
            unsigned frees = fake_runtime_calls(FAKE_RT_FREE_PHYSICAL);
            fake_fail_free(123);
            assert(rtsMemFreePhysical(&p) == 123 && p);
            assert(fake_runtime_calls(FAKE_RT_FREE_PHYSICAL) == frees + alias);
            expect_free(3840);
            assert(rtsMemFreePhysical(&p) == 0 && !p);
            assert(fake_runtime_calls(FAKE_RT_FREE_PHYSICAL) == frees + 2 * alias);
            expect_free(3968);
        }
    }
    expect_free(3968);
}

static void test_acl_pages(void) {
    void *ptr = NULL;
    fake_page_size(2 * MIB);
    void *blocks[512];
    for (unsigned i = 0; i < 512; ++i) assert(aclrtMalloc(&blocks[i], MIB, 0) == 0);
    expect_free(2944);
    for (unsigned i = 0; i < 512; ++i) assert(aclrtFree(blocks[i]) == 0);
    expect_free(3968);
    assert(aclrtMalloc(&ptr, 512 * MIB, 0) == 0);
    expect_free(3454);
    fake_fail_free(123);
    assert(aclrtFree(ptr) == 123);
    expect_free(3454);
    assert(aclrtFree(ptr) == 0);
    assert(aclrtMallocAlign32(&ptr, 512 * MIB, 0) == 0);
    expect_free(3456);
    assert(aclrtFree(ptr) == 0);
    assert(aclrtMallocAlign32(&ptr, 2 * MIB + 1024, 0) == 0);
    expect_free(3964);
    assert(aclrtFree(ptr) == 0);
    assert(aclrtMallocWithCfg(&ptr, 2 * MIB, 0, NULL) == 0);
    expect_free(3966);
    assert(aclrtFree(ptr) == 0);
    assert(aclrtMalloc(&ptr, 1024 * MIB, 6) == 0);
    expect_free(2944);
    assert(aclrtFree(ptr) == 0);
    unsigned before = fake_releases();
    assert(aclrtMalloc(&ptr, 4096 * MIB, 0) == 207001 && !ptr);
    assert(fake_releases() == before + 1);
    expect_free(3968);
}

static void test_shared_pages(void) {
    void *first, *tail, *other, *denied = NULL;
    fake_page_size(2 * MIB);
    assert(aclrtMallocAlign32(&other, 4094 * MIB, 0) == 0);
    fake_page_size(4096);
    fake_address(8192 * MIB);
    assert(aclrtMalloc(&first, MIB, 2) == 0);
    fake_address(8194 * MIB);
    assert(aclrtMallocAlign32(&denied, MIB - 4096, 2) == 207001 && !denied);
    assert(fake_releases() == 1);
    fake_address(8193 * MIB + 4096);
    assert(aclrtMallocAlign32(&tail, MIB - 4096, 2) == 0);
    assert(aclrtFree(other) == 0);
    expect_free(3966);
    assert(aclrtFree(first) == 0);
    expect_free(3966);
    fake_fail_free(123);
    assert(aclrtFree(tail) == 123);
    expect_free(3966);
    assert(aclrtFree(tail) == 0);
    expect_free(3968);

    fake_address(17 * MIB);
    assert(aclrtMallocAlign32(&first, 2 * MIB, 2) == 0);
    expect_free(3964);
    assert(aclrtFree(first) == 0);
    expect_free(3968);
}

static void test_shared_delegation(void *acl) {
    int (*cached)(void **, size_t, int) = acl ? dlsym(acl, "aclrtMallocCached") : aclrtMallocCached;
    int (*release)(void *) = acl ? dlsym(acl, "aclrtFree") : aclrtFree;
    unsigned (*released)(void) = acl ? dlsym(acl, "fake_releases") : fake_releases;
    void *(*last)(void) = acl ? dlsym(acl, "fake_last_acl_release") : fake_last_acl_release;
    assert(cached && release && released && last);
    void *other, *first;
    fake_page_size(2 * MIB);
    assert(aclrtMallocAlign32(&other, 4094 * MIB, 0) == 0);
    fake_page_size(4096);
    fake_address(8192 * MIB);
    assert(aclrtMallocAlign32(&first, MIB, 2) == 0);
    if (acl) fake_page_size(2 * MIB);
    unsigned before = released();
    unsigned allocs = fake_runtime_calls(FAKE_RT_MEM_ALLOC);
    void *tail = first;
    fake_address(8194 * MIB);
    assert(cached(&tail, 4096, 2) == 207001 && !tail);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == allocs + 1);
    assert(released() == before + 1 && last() == (void *)(8194 * MIB));
    if (acl) assert(fake_releases() == 0);
    fake_address(8193 * MIB);
    assert(cached(&tail, 4096, 2) == 0 && tail);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == allocs + 2);
    assert(aclrtFree(other) == 0);
    assert(aclrtFree(first) == 0);
    expect_free(3966);
    assert(release(tail) == 0);
    expect_free(3968);
}

static void test_delegated_scratch(int deny) {
    void *direct = NULL, *scratch = NULL, *scratch2 = NULL, *outer = NULL;
    fake_page_size(2 * MIB);
    assert(rtMemAlloc(&direct, 3 * MIB, 0, 0, NULL) == 0);
    expect_free(3964);
    assert(rtFree(direct) == 0);

    fake_scratch_output(&scratch);
    int rc = aclrtMallocCached(&outer, 3 * MIB, 0);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 2);
    if (getenv("FAKE_OUTER_FAILURE")) {
        assert(rc == 37 && scratch && !outer);
        expect_free(3964);
        fake_scratch_output(NULL);
        assert(rtFree(scratch) == 0);
        expect_free(3968);
        return;
    }
    assert(rc == 0 && scratch && outer && scratch != outer);
    if (!deny) expect_free(3960);
    assert(aclrtFree(outer) == 0);
    if (!deny) {
        expect_free(3964);
        fake_scratch_output(NULL);
        assert(rtFree(scratch) == 0);
        expect_free(3968);
        return;
    }

    fake_scratch_output(&scratch2);
    fake_address(16384 * MIB);
    assert(aclrtMallocCached(&outer, 3 * MIB, 0) == 0);
    assert(scratch2 && outer && scratch2 != outer);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 3);
    assert(aclrtFree(outer) == 0);
    fake_scratch_output(NULL);
    void *large = NULL;
    fake_address(32768 * MIB);
    assert(rtMemAlloc(&large, 4090 * MIB, 0, 0, NULL) == 207001 && !large);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 3);
    assert(rtFree(scratch) == 0);
    assert(rtFree(scratch2) == 0);
    expect_free(3968);
}

static void test_delegated_padding_boundary(void) {
    void *outer = NULL;
    fake_page_size(4096);
    fake_address(8194 * MIB - 4096);
    assert(aclrtMallocCached(&outer, 4096, 0) == 0);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 1);
    expect_free(3964);
    assert(aclrtFree(outer) == 0);
    expect_free(3968);

    void *other = NULL;
    fake_page_size(2 * MIB);
    assert(aclrtMallocAlign32(&other, 4094 * MIB, 0) == 0);
    fake_page_size(4096);
    fake_address(8194 * MIB - 4096);
    unsigned before = fake_releases();
    assert(aclrtMallocCached(&outer, 4096, 0) == 207001 && !outer);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 2);
    assert(fake_releases() == before + 1);
    assert(fake_last_acl_release() == (void *)(8194 * MIB - 4096));
    assert(aclrtFree(other) == 0);
    expect_free(3968);
}

static void test_delegated_rollback_retry(void) {
    fake_page_size(4096);
    fake_address(8193 * MIB);
    void *outer = NULL;
    int rc = aclrtMallocCached(&outer, 2 * MIB, 0);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 2);
    if (rc != 207001) fprintf(stderr, "padded ACL retry returned %d, expected 207001\n", rc);
    assert(rc == 207001 && !outer);
    assert(fake_releases() == 2);
    assert(fake_runtime_calls(FAKE_RT_FREE) == 1);
    assert(fake_last_acl_release() == (void *)(8196 * MIB));

    fake_address(8193 * MIB);
    // Policy 6 skips ACL padding in the hook. The aligned retry fits.
    assert(aclrtMallocCached(&outer, 2 * MIB, 6) == 0);
    assert(outer == (void *)(8196 * MIB));
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 4);
    assert(fake_runtime_calls(FAKE_RT_FREE) == 2);
    assert(fake_releases() == 3);
    assert(aclrtFree(outer) == 0);
}

static void test_shared_span(int gap) {
    void *other, *first, *last = NULL, *middle = NULL;
    fake_page_size(2 * MIB);
    assert(aclrtMallocAlign32(&other, 4092 * MIB, 0) == 0);
    fake_page_size(4096);
    fake_address(8192 * MIB);
    assert(aclrtMallocAlign32(&first, MIB, 2) == 0);
    if (gap) {
        fake_address(8195 * MIB);
        assert(aclrtMallocAlign32(&last, MIB, 2) == 0);
    }
    size_t size = (gap ? 2 : 3) * MIB;
    fake_address(8196 * MIB);
    assert(aclrtMallocAlign32(&middle, size, 2) == 207001 && !middle);
    assert(fake_releases() == 1);
    fake_address(8193 * MIB);
    assert(aclrtMallocAlign32(&middle, size, 2) == 0 && middle);
    assert(aclrtFree(other) == 0);
    assert(aclrtFree(first) == 0);
    if (last) assert(aclrtFree(last) == 0);
    expect_free(3964);
    assert(aclrtFree(middle) == 0);
    expect_free(3968);
}

static void test_acl_delegation(int (*allocate)(void **, size_t, int), int (*release)(void *)) {
    void *ptr = NULL;
    fake_fail_alloc(456);
    assert(allocate(&ptr, 512 * MIB, 0) == 456 && !ptr);
    expect_free(3968);
    assert(allocate(&ptr, 512 * MIB, 0) == 0);
    expect_free(3456);
    assert(release(ptr) == 0);
    expect_free(3968);
    assert(allocate(&ptr, 2304 * MIB, 0) == 0);
    expect_free(1664);
    assert(release(ptr) == 0);
    expect_free(3968);
}

static void test_acl_rollback(void *acl, int fail) {
    int (*cached)(void **, size_t, int) = dlsym(acl, "aclrtMallocCached");
    void (*scratch_output)(void **) = dlsym(acl, "fake_scratch_output");
    if (fail) {
        void (*set_page)(uint32_t) = dlsym(acl, "fake_page_size");
        void (*fail_free)(int) = dlsym(acl, "fake_fail_free");
        assert(cached && set_page && fail_free);
        set_page(2 * MIB);
        fail_free(123);
        fake_address(8192 * MIB);
        void *ptr = NULL;
        cached(&ptr, 4096 * MIB, 0);
        abort();
    }
    unsigned (*releases)(void) = dlsym(acl, "fake_releases");
    void *(*last_release)(void) = dlsym(acl, "fake_last_acl_release");
    void *(*separate_output)(void) = dlsym(acl, "fake_separate_output");
    assert(cached && scratch_output && releases && last_release && separate_output);
    void *scratch = NULL, *outer = NULL;
    scratch_output(&scratch);
    assert(cached(&outer, 2304 * MIB, 0) == 207001);
    scratch_output(NULL);
    assert(scratch && !outer && scratch != separate_output());
    assert(releases() == 1 && last_release() == separate_output());
    assert(fake_allocations() == 1 && fake_releases() == 0);
    assert(fake_runtime_calls(FAKE_RT_MEM_ALLOC) == 1);
    assert(fake_runtime_calls(FAKE_RT_FREE) == 0);
    expect_free(1664);
    int (*release)(void *) = dlsym(acl, "aclrtFree");
    assert(release && release(scratch) == 0);
    assert(releases() == 2 && last_release() == scratch);
    assert(fake_releases() == 0);
    expect_free(3968);
}

static void test_acl_handle(const char *order) {
    int linked_first = !strcmp(order, "linked-first");
    if (linked_first) expect_free(3968);
    void *acl = dlopen("libascendcl.so", RTLD_NOW | RTLD_LOCAL);
    assert(acl);
    if (!strcmp(order, "rollback-first") || !strcmp(order, "rollback-fail")) {
        test_acl_rollback(acl, !strcmp(order, "rollback-fail"));
        assert(dlclose(acl) == 0);
        return;
    }
    int (*allocate)(void **, size_t, int) = dlsym(acl, "aclrtMallocAlign32");
    int (*release)(void *) = dlsym(acl, "aclrtFree");
    int (*query)(int, size_t *, size_t *) = dlsym(acl, "aclrtGetMemInfo");
    unsigned (*queries)(void) = dlsym(acl, "fake_queries");
    unsigned (*allocations)(void) = dlsym(acl, "fake_allocations");
    void (*fail_free)(int) = dlsym(acl, "fake_fail_free");
    void (*fail_alloc)(int) = dlsym(acl, "fake_fail_alloc");
    assert(allocate && release && query && queries && allocations && fail_free && fail_alloc);
    if (!linked_first) expect_free(3968);
    void *ptr = NULL;
    assert(allocate(&ptr, 512 * MIB, 0) == 0);
    expect_free(3456);
    size_t free, total;
    assert(query(1, &free, &total) == 0 && free == 3456 * MIB && total == 4096 * MIB);
    assert(queries() == 1 && fake_queries() == 2);
    void *denied = NULL;
    assert(allocate(&denied, 4096 * MIB, 0) == 207001);
    assert(!denied && allocations() == 1);
    fail_free(123);
    assert(release(ptr) == 123);
    expect_free(3456);
    assert(release(ptr) == 0);
    expect_free(3968);
    fail_alloc(456);
    assert(allocate(&ptr, 512 * MIB, 0) == 456);
    expect_free(3968);
    int (*cached)(void **, size_t, int) = dlsym(acl, "aclrtMallocCached");
    assert(cached);
    test_acl_delegation(cached, release);
    void (*set_page)(uint32_t) = dlsym(acl, "fake_page_size");
    unsigned (*released)(void) = dlsym(acl, "fake_releases");
    assert(set_page && released);
    set_page(2 * MIB);
    unsigned before = released();
    assert(cached(&ptr, 4096 * MIB, 0) == 207001 && !ptr);
    assert(released() == before + 1 && fake_releases() == 0);
    expect_free(3968);
    assert(cached(&ptr, 128 * MIB, 0) == 0);
    expect_free(3838);
    assert(release(ptr) == 0);
    expect_free(3968);

    set_page(4096);
    test_shared_delegation(acl);
    assert(dlclose(acl) == 0);
}

/* Driver ID 1 belongs to visible device 0, while visible device 1 is another card. */
static void test_configured_allocations(void) {
    int (*const allocators[])(void **, size_t, int, void *) = {
        aclrtMallocWithCfg, aclrtMallocForTaskScheduler,
    };
    uint32_t attr[] = {2, 0, 0};
    struct { uint32_t *attrs; size_t count; } config = {attr, 1};
    for (size_t i = 0; i < sizeof allocators / sizeof allocators[0]; ++i) {
        void *allocation = NULL;
        attr[1] = 2;
        assert(allocators[i](&allocation, 3072 * MIB, 0, &config) == 107001);
        assert(!allocation);
        expect_free(3968);

        attr[1] = 1;
        assert(allocators[i](&allocation, 3072 * MIB, 0, &config) == 0);
        expect_free(896);
        assert(setenv("FAKE_DEVICE", "1", 1) == 0);
        expect_free(3968);
        assert(aclrtFreeWithDevSync(allocation) == 0);
        expect_free(3968);
        assert(setenv("FAKE_DEVICE", "0", 1) == 0);
        expect_free(3968);
    }
}

static void test_allocations(void) {
    void *allocation = NULL, *denied = NULL;
    assert(aclrtMalloc(&allocation, 3072 * MIB, 0) == 0);
    assert(aclrtMalloc(&denied, 2048 * MIB, 0) == 207001);
    assert(!denied && fake_allocations() == 1);
    expect_free(896);

    fake_fail_free(123);
    assert(aclrtFree(allocation) == 123);
    expect_free(896);
    assert(aclrtFree(allocation) == 0);
    expect_free(3968);
    fake_fail_alloc(456);
    assert(aclrtMalloc(&denied, 3072 * MIB, 0) == 456);
    expect_free(3968);

    test_acl_delegation(aclrtMallocCached, aclrtFree);
    test_configured_allocations();

    struct { uint32_t kind, allocation, attr, device, location; uint64_t reserve; } port = {
        .device = 1, .location = 1,
    };
    for (unsigned alias = 0; alias < 2; ++alias) {
        void *retained = NULL;
        fake_physical_alias(alias);
        unsigned allocs = fake_runtime_calls(FAKE_RT_MALLOC_PHYSICAL);
        assert(aclrtMallocPhysical(&allocation, 3072 * MIB, &port, 0) == 0);
        assert(fake_runtime_calls(FAKE_RT_MALLOC_PHYSICAL) == allocs + alias);
        expect_free(3968);
        assert(setenv("FAKE_DEVICE", "1", 1) == 0);
        expect_free(896);
        assert(aclrtMemRetainAllocationHandle(allocation, &retained) == 0);
        assert(retained == allocation);
        assert(aclrtFreePhysical(allocation) == 0);
        expect_free(896);
        assert(setenv("FAKE_DEVICE", "0", 1) == 0);
        assert(aclrtFreePhysical(retained) == 0);
        assert(setenv("FAKE_DEVICE", "1", 1) == 0);
        expect_free(3968);
        assert(setenv("FAKE_DEVICE", "0", 1) == 0);
    }
}

int main(int argc, char **argv) {
    assert(argc == 7);
    const char *local = getenv("NPU_LOCAL_SHM_PATH");
    const char *allocations = getenv("FAKE_TEST_ALLOCATIONS");
    if (local) {
        uint64_t quota = strtoull(getenv("NPU_MEMORY_LIMIT_MB"), NULL, 10) * MIB;
        const char *used_env = getenv("FAKE_USED_MB");
        uint64_t used = used_env ? strtoull(used_env, NULL, 10) * MIB : 1024 * MIB;
        domain(local, 7, quota, used);
        domain(local, 3, quota, allocations ? 0 : 2048 * MIB);
    }
    if (getenv("FAKE_ACL_HANDLE")) {
        test_acl_handle(getenv("FAKE_ACL_HANDLE"));
        return 0;
    }
    if (allocations) {
        if (!strncmp(allocations, "runtime-", 8)) {
            test_runtime(allocations);
        } else if (!strcmp(allocations, "pages")) {
            test_acl_pages();
        } else if (!strcmp(allocations, "shared-pages")) {
            test_shared_pages();
        } else if (!strcmp(allocations, "shared-delegation")) {
            test_shared_delegation(NULL);
        } else if (!strcmp(allocations, "delegated-scratch")) {
            test_delegated_scratch(0);
        } else if (!strcmp(allocations, "delegated-scratch-quota")) {
            test_delegated_scratch(1);
        } else if (!strcmp(allocations, "delegated-padding-boundary")) {
            test_delegated_padding_boundary();
        } else if (!strcmp(allocations, "delegated-rollback-retry")) {
            test_delegated_rollback_retry();
        } else if (!strcmp(allocations, "shared-span") || !strcmp(allocations, "shared-gap")) {
            test_shared_span(!strcmp(allocations, "shared-gap"));
        } else if (!strcmp(allocations, "no-padding")) {
            void *ptr = NULL;
            fake_page_size(2 * MIB);
            assert(aclrtMalloc(&ptr, 2 * MIB, 0) == 0);
            expect_free(3966);
            assert(aclrtFree(ptr) == 0);
            expect_free(3968);
        } else {
            test_allocations();
        }
        return 0;
    }
    uint64_t kind = strtoull(argv[1], NULL, 10);
    uint64_t expected_result = strtoull(argv[2], NULL, 10);
    size_t expected_free = strtoull(argv[3], NULL, 10);
    size_t expected_total = strtoull(argv[4], NULL, 10);
    unsigned expected_device_queries = strtoul(argv[5], NULL, 10);
    int null_output = atoi(argv[6]);
    size_t free = 111, total = 222;
    size_t *free_out = null_output == 1 ? NULL : &free;
    size_t *total_out = null_output == 2 ? NULL : &total;
    unsigned (*queries)(void) = fake_queries;
    uint64_t (*last_kind)(void) = fake_last_kind;
    uint64_t result;
    const char *acl_query = getenv("FAKE_ACL_QUERY");
    if (acl_query && !strcmp(acl_query, "handle")) {
        void *acl = dlopen("libascendcl.so", RTLD_LOCAL | RTLD_NOW);
        assert(acl);
        int (*query)(int, size_t *, size_t *) = dlsym(acl, "aclrtGetMemInfo");
        queries = dlsym(acl, "fake_queries");
        last_kind = dlsym(acl, "fake_last_kind");
        assert(query && queries && last_kind);
        result = (uint64_t)query((int)kind, free_out, total_out);
        // libruntime and libascendcl have independent native query counters.
        assert(fake_queries() == 0);
    } else if (acl_query) {
        result = (uint64_t)aclrtGetMemInfo((int)kind, free_out, total_out);
    } else {
        result = rtMemGetInfoEx(kind, free_out, total_out);
    }
    if (result != expected_result || free != expected_free || total != expected_total ||
        queries() != 1 || last_kind() != kind ||
        fake_device_queries() != expected_device_queries) {
        fprintf(stderr, "kind=%" PRIu64 " result=%" PRIu64 " free=%zu total=%zu native_calls=%u device_calls=%u\n",
                kind, result, free, total, queries(), fake_device_queries());
        return 1;
    }
    if (getenv("FAKE_COLD_QUERY")) {
        assert(local);
        assert_supervisor_published(local);
    }
    return 0;
}
