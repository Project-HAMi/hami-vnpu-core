#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdint.h>
#include <stdlib.h>

#ifdef FORBID_LOAD
__attribute__((constructor)) static void forbid_load(void) {
    // Loading an SDK/driver during an ordinary command is itself a failure.
    abort();
}
#endif

int aclrtMallocAlign32(void **out, size_t size, int policy) {
    (void)out; (void)size; (void)policy;
    return 42;
}

__attribute__((weak)) void *ompt_start_tool(unsigned version, const char *runtime) {
    (void)version;
    (void)runtime;
    return NULL;
}

void *next_ompt_tool(void) {
    void *volatile next = dlsym(RTLD_NEXT, "ompt_start_tool");
    return next;
}

int local_symbol_visible(void) {
    return dlsym(RTLD_DEFAULT, "local_symbol_visible") == (void *)local_symbol_visible;
}

uint64_t rtFree(uint64_t address) {
    (void)address;
    return 73;
}

uint64_t rtMalloc(uint64_t out, uint64_t size, uint32_t type, uint16_t module) {
    (void)size;
    (void)type;
    (void)module;
    *(uint64_t *)(uintptr_t)out = 0x1234;
    return 0;
}
