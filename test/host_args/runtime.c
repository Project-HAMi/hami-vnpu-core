#include <assert.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stddef.h>

static _Thread_local unsigned capture_status;
static _Thread_local int capture_error;
static _Thread_local int current_device;
static _Atomic uintptr_t updating_stream;
static _Atomic int update_begin_error, update_end_error;
void fake_capture(unsigned status, int error) { capture_status = status; capture_error = error; }
void fake_update_errors(int begin_error, int end_error) {
    atomic_store(&update_begin_error, begin_error);
    atomic_store(&update_end_error, end_error);
}
int fake_begin_task_update(void *stream, void *group) {
    assert(stream && group == (void *)0xabcd);
    int error = atomic_load(&update_begin_error);
    if (!error) assert(!atomic_exchange(&updating_stream, (uintptr_t)stream));
    return error;
}
int fake_end_task_update(void *stream) {
    int error = atomic_load(&update_end_error);
    if (!error) assert(atomic_exchange(&updating_stream, 0) == (uintptr_t)stream);
    return error;
}
int rtsStreamBeginTaskUpdate(void *stream, void *group) { return fake_begin_task_update(stream, group); }
int rtsStreamEndTaskUpdate(void *stream) { return fake_end_task_update(stream); }
int rtStreamGetCaptureInfo(uint64_t stream, unsigned *status, uint64_t *model) {
    (void)stream; *status = capture_status; *model = 0; return capture_error;
}
int rtGetDevice(int *device) { *device = current_device; return 0; }
int rtSetDevice(int device) {
    if (device < 0 || device > 1) return 107001;
    current_device = device; return 0;
}
int rtGetDevicePhyIdByIndex(unsigned device, unsigned *physical) {
    if (device > 1) return 107001;
    *physical = device; return 0;
}
int rtCtxGetCurrent(uint64_t *context) { *context = UINT64_C(0x1000) + current_device; return 0; }
int rtCtxSetCurrent(void *context) { return rtSetDevice((int)((uintptr_t)context - 0x1000)); }
int rtStreamCreate(uint64_t *stream, int priority) { (void)priority; *stream = 42; return 0; }
size_t rtEventCreate(uint64_t *event) { *event = 42; return 0; }
int aclrtCreateEventExWithFlag(uint64_t *event, unsigned flag) {
    static _Atomic uint64_t next = 42;
    assert(flag == 8);
    *event = atomic_fetch_add(&next, 1);
    return 0;
}
int aclrtQueryEventStatus(uint64_t event, int *status) { assert(event); *status = 1; return 0; }
size_t rtEventRecord(uint64_t event, uint64_t stream) {
    assert(event && stream && atomic_load(&updating_stream) != stream);
    return 0;
}
size_t rtStreamWaitEvent(uint64_t stream, uint64_t event) { (void)stream; (void)event; return 0; }
int rtStreamSynchronize(uint64_t stream) { (void)stream; return 0; }
int rtDeviceSynchronize(void) { return 0; }
size_t rtEventElapsedTime(float *ms, uint64_t start, uint64_t end) { (void)start; (void)end; *ms = 1; return 0; }
uint64_t rtAicpuKernelLaunchExWithArgs(unsigned a, uint64_t b, unsigned c, uint64_t d, uint64_t e, uint64_t f, unsigned g) { return 0; }
uint64_t rtAicpuKernelLaunchWithFlag(uint64_t a, unsigned b, uint64_t c, uint64_t d, uint64_t e, unsigned f) { return 0; }
uint64_t rtKernelLaunchWithFlagV2(uint64_t a, unsigned b, uint64_t c, uint64_t d, uint64_t e, unsigned f, uint64_t g) { return 0; }
uint64_t rtKernelLaunchWithHandleV2(uint64_t a, uint64_t b, unsigned c, uint64_t d, uint64_t e, uint64_t f, uint64_t g) { return 0; }
uint64_t rtModelExecute(uint64_t a, uint64_t b, unsigned c) { return 0; }

// Link dependencies only: the fixture supplies initialized per-card local SHM
// and reserves its manager slot, so admission must not reach real DCMI queries.
int dcmi_init(void) { return -1; }
int dcmi_get_card_list(int *count, int *cards, int capacity) { *count = 0; return -1; }
int dcmi_get_card_id_device_id_from_phyid(int *card, int *device, unsigned physical) { return -1; }
int dcmi_get_device_resource_info(int card, int device, void *out, int *count) { return -1; }
