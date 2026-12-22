#ifndef GGFM_SERVER_H
#define GGFM_SERVER_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

uint32_t ggfm_server_abi_version(void);
int32_t ggfm_ch3_guest_bonus(int64_t stage_id, uint32_t hinted_slots, int32_t level, int32_t base_score);
const char *ggfm_server_policy_sha256(void);
int32_t ggfm_server_start(const char *data_dir_utf8, void *android_asset_manager,
                          int64_t device_unix_seconds,
                          int32_t utc_offset_minutes,
                          const char *capability_utf8);
int32_t ggfm_server_start_local(const char *, void *, int64_t, int32_t, const char *);
int32_t ggfm_server_dispatch(const char *method, const char *path, const char *capability,
                             uint64_t seq, int64_t seconds, int32_t offset,
                             const uint8_t *data, size_t len,
                             void (*output)(void *, const uint8_t *, size_t), void *context);
const char *ggfm_server_endpoint(void);
int32_t ggfm_server_begin_login(int64_t device_unix_seconds, int32_t utc_offset_minutes);
int64_t ggfm_server_active_usn(void);
size_t ggfm_server_drain_logs(char *buffer, size_t capacity);
int32_t ggfm_server_slots(const char *directory, int32_t action, int64_t usn, const char *alias, uint8_t *output, size_t capacity);
int32_t ggfm_server_prepare_shutdown(void);
int32_t ggfm_server_stop(void);

#ifdef __cplusplus
}
#endif

#endif
