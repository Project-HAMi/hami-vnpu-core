#define _POSIX_C_SOURCE 200809L
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "runtime_paths.h"

#define MIB ((size_t)1024 * 1024)
static unsigned queries, device_queries;
static uint64_t last_kind;

unsigned fake_queries(void) { return queries; }
unsigned fake_device_queries(void) { return device_queries; }
uint64_t fake_last_kind(void) { return last_kind; }

static unsigned logical_device(void) {
    const char *value = getenv("FAKE_DEVICE");
    return value ? (unsigned)atoi(value) : 0;
}

int rtGetDevice(int *device) {
    ++device_queries;
    if (getenv("FAKE_NO_DEVICE")) return 107001;
    *device = (int)logical_device();
    return 0;
}

int rtGetDevicePhyIdByIndex(unsigned logical, unsigned *physical) {
    if (logical > 1) return 107001;
    *physical = logical ? 3 : 7;
    return 0;
}

static uint64_t mem_info(uint64_t kind, size_t *free, size_t *total) {
    ++queries;
    last_kind = kind;
    if (!free || !total) return 101;
    const char *device = getenv("FAKE_QUERY_SELECT_DEVICE");
    if (device && setenv("FAKE_DEVICE", device, 1) != 0) abort();
    switch (kind) {
        case 0: *free = 1024 * MIB; *total = 2048 * MIB; return 0;
        case 1: *free = 6144 * MIB; *total = 8192 * MIB; return 0;
        case 2: *free = 6144 * MIB; *total = 8192 * MIB; return 0;
        case 4: *free = 256 * MIB; *total = 512 * MIB; return 0;
        case 5: *free = 0; *total = 256 * MIB; return 0;
        case 8: *free = 0; *total = 0; return 0;
        case 12: *free = 32 * MIB; *total = 64 * MIB; return 0;
        default:
            /* Preserve native errors and their output behavior. */
            *free = 333;
            *total = 444;
            return kind == 10 ? 207000 : 107001;
    }
}

uint64_t rtMemGetInfoEx(uint64_t kind, size_t *free, size_t *total) {
    return mem_info(kind, free, total);
}

int aclrtGetMemInfo(int kind, size_t *free, size_t *total) {
    return (int)mem_info((uint64_t)kind, free, total);
}

static unsigned allocations;
static unsigned releases;
static void *last_acl_release;
static uint32_t page_size;
static uintptr_t next_address;
static int next_alloc_error, next_free_error, physical_alias;
static int runtime_alias;
static unsigned runtime_calls[FAKE_RUNTIME_PATH_COUNT];
static uint32_t memory_type = 2;
static void **scratch_output;

unsigned fake_allocations(void) { return allocations; }
void fake_address(uintptr_t addr) { next_address = addr; }
unsigned fake_releases(void) { return releases; }
void *fake_last_acl_release(void) { return last_acl_release; }
void *fake_separate_output(void) { return &scratch_output; }
void fake_page_size(uint32_t size) { page_size = size; }
void fake_runtime_alias(int enabled) { runtime_alias = enabled; }
unsigned fake_runtime_calls(enum fake_runtime_path path) { return runtime_calls[path]; }

int rtPointerGetAttributes(uint32_t *attrs, const void *ptr) {
    if (!ptr || !page_size) return 207000;
    attrs[0] = memory_type;
    attrs[1] = 1;
    attrs[2] = logical_device();
    attrs[3] = page_size;
    return 0;
}

int rtGetSocSpec(const char *section, const char *key, char *value, uint32_t len) {
    const char *mode = getenv("FAKE_TEST_ALLOCATIONS");
    if (!mode || strcmp(mode, "no-padding") || len < 2 ||
        strcmp(section, "AICoreSpec") || strcmp(key, "padding_size")) return 207000;
    memcpy(value, "0", 2);
    return 0;
}

int aclrtPointerGetAttributes(const void *ptr, uint32_t *attrs) {
    if (!ptr || !page_size) return 207000;
    attrs[1] = 1;
    attrs[2] = page_size;
    return 0;
}
void fake_scratch_output(void **output) { scratch_output = output; }
void fake_fail_alloc(int error) { next_alloc_error = error; }
void fake_fail_free(int error) { next_free_error = error; }
void fake_physical_alias(int enabled) { physical_alias = enabled; }

static int allocate(void **output) {
    if (next_alloc_error) {
        int result = next_alloc_error;
        next_alloc_error = 0;
        return result;
    }
    ++allocations;
    *output = (void *)(next_address ? next_address : (uintptr_t)4096 * allocations);
    next_address = 0;
    return 0;
}

static int release(void) {
    ++releases;
    int result = next_free_error;
    next_free_error = 0;
    return result;
}

int aclrtMalloc(void **output, size_t size, int policy) {
    (void)size; (void)policy;
    return allocate(output);
}

int aclrtMallocAlign32(void **output, size_t size, int policy) {
    (void)size; (void)policy;
    return allocate(output);
}

/* The fake native allocator accepts the current driver ID or its visible ordinal. */
static int validate_malloc_config(uint64_t config) {
    if (!config) return 0;
    struct { const uint32_t *attrs; size_t count; } cfg;
    memcpy(&cfg, (const void *)(uintptr_t)config, sizeof(cfg));
    if (cfg.count && !cfg.attrs) return 107001;
    unsigned logical = logical_device();
    unsigned driver_id = logical + 1;
    unsigned configured = driver_id;
    for (size_t i = 0; i < cfg.count; ++i) {
        if (cfg.attrs[i * 3] == 2) configured = cfg.attrs[i * 3 + 1];
    }
    return configured == driver_id || configured == logical ? 0 : 107001;
}

uint64_t rtMemAlloc(uint64_t output, uint64_t size, uint32_t policy,
                    uint32_t flags, uint64_t config) {
    ++runtime_calls[FAKE_RT_MEM_ALLOC];
    (void)size; (void)policy;
    memory_type = flags == 1 ? 4 : 2;
    int result = validate_malloc_config(config);
    if (result) return (uint64_t)result;
    return (uint64_t)allocate((void **)(uintptr_t)output);
}

uint64_t rtsMalloc(uint64_t output, uint64_t size, uint32_t policy,
                   uint32_t flags, uint64_t config) {
    if (runtime_alias) return rtMemAlloc(output, size, policy, flags, config);
    memory_type = flags == 1 ? 4 : 2;
    return (uint64_t)allocate((void **)(uintptr_t)output);
}

uint64_t rtDvppMalloc(void **output, uint64_t size, uint16_t module) {
    (void)size; (void)module;
    memory_type = 4;
    return (uint64_t)allocate(output);
}

int aclrtMallocCached(void **output, size_t size, int policy) {
    void *tmp = NULL;
    int result = (int)rtMemAlloc((uintptr_t)&tmp, size, (uint32_t)policy, 0, 0);
    const char *mode = getenv("FAKE_TEST_ALLOCATIONS");
    if (result == 207001 && mode && !strcmp(mode, "delegated-rollback-retry")) {
        next_address = 8196 * MIB;
        result = (int)rtMemAlloc((uintptr_t)&tmp, size, (uint32_t)policy, 0, 0);
    }
    if (result) return result;
    if (scratch_output) {
        *scratch_output = tmp;
        if (getenv("FAKE_OUTER_FAILURE")) return 37;
        *output = &scratch_output;
    } else {
        *output = tmp;
    }
    return 0;
}

int aclrtMallocWithCfg(void **output, size_t size, int policy, void *config) {
    return (int)rtMemAlloc((uintptr_t)output, size, (uint32_t)policy, 0, (uintptr_t)config);
}

int aclrtMallocForTaskScheduler(void **output, size_t size, int policy, void *config) {
    return (int)rtMemAlloc((uintptr_t)output, size, (uint32_t)policy, 1, (uintptr_t)config);
}

int aclrtFree(void *address) {
    last_acl_release = address;
    int result = release();
    if (getenv("FAKE_FREE_MARKER"))
        fprintf(stderr, "fake aclrtFree address=%p count=%u rc=%d\n", address, releases, result);
    return result;
}

uint64_t rtFree(uint64_t address) {
    ++runtime_calls[FAKE_RT_FREE];
    (void)address;
    return (uint64_t)release();
}

uint64_t rtFreeWithDevSync(uint64_t address) {
    return runtime_alias ? rtFree(address) : (uint64_t)release();
}

uint64_t rtsFree(uint64_t address) {
    return runtime_alias ? rtFree(address) : (uint64_t)release();
}
uint64_t rtDvppFree(uint64_t address) { return rtFree(address); }

uint64_t rtsMemMallocPhysical(void **handle, size_t size, uint32_t policy, void *cfg) {
    (void)size; (void)policy; (void)cfg;
    return (uint64_t)allocate(handle);
}

uint64_t rtFreePhysical(void *handle) {
    ++runtime_calls[FAKE_RT_FREE_PHYSICAL];
    (void)handle;
    return (uint64_t)release();
}

uint64_t rtsMemFreePhysical(void **handle) {
    if (!handle) return 107000;
    uint64_t rc = runtime_alias ? rtFreePhysical(*handle) : (uint64_t)release();
    if (!rc) *handle = NULL;
    return rc;
}

int aclrtFreeWithDevSync(void *address) {
    return (int)rtFree((uintptr_t)address);
}

uint64_t rtMallocPhysical(uint64_t output, uint64_t size, uint64_t prop, uint64_t flags) {
    ++runtime_calls[FAKE_RT_MALLOC_PHYSICAL];
    (void)size; (void)prop; (void)flags;
    return (uint64_t)allocate((void **)(uintptr_t)output);
}

int aclrtMallocPhysical(void **handle, size_t size, const void *prop, uint64_t flags) {
    if (physical_alias) {
        const uint32_t *acl_prop = prop;
        uint32_t runtime_prop[] = {1, acl_prop[3]};
        return (int)rtMallocPhysical((uintptr_t)handle, size, (uintptr_t)runtime_prop, flags);
    }
    return allocate(handle);
}

int aclrtMemRetainAllocationHandle(void *address, void **handle) {
    *handle = address;
    return 0;
}

int aclrtFreePhysical(void *handle) {
    (void)handle;
    return release();
}

/* A memory query must not create compute resources or apply spatial budgets. */
static void unexpected(void) {
    fputs("memory query initialized compute resources\n", stderr);
    _Exit(97);
}
int rtSetDevice(int device) { (void)device; unexpected(); return 97; }
int aclrtSetDevice(int device) { (void)device; unexpected(); return 97; }
int aclrtGetDeviceResLimit(int device, int resource, unsigned *value) {
    (void)device; (void)resource; (void)value; unexpected(); return 97;
}
int aclrtSetDeviceResLimit(int device, int resource, unsigned value) {
    (void)device; (void)resource; (void)value; unexpected(); return 97;
}
