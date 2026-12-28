#ifndef VNPU_TEST_MEMORY_INFO_RUNTIME_PATHS_H
#define VNPU_TEST_MEMORY_INFO_RUNTIME_PATHS_H

enum fake_runtime_path {
    FAKE_RT_MEM_ALLOC,
    FAKE_RT_FREE,
    FAKE_RT_MALLOC_PHYSICAL,
    FAKE_RT_FREE_PHYSICAL,
    FAKE_RUNTIME_PATH_COUNT,
};

unsigned fake_runtime_calls(enum fake_runtime_path path);

#endif
