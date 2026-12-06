#ifndef VAPOR_APP_CORE_H
#define VAPOR_APP_CORE_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct VaporCoreHandle VaporCoreHandle;

VaporCoreHandle *vapor_core_new(const char *db_path, const char *device_id);
void vapor_core_free(VaporCoreHandle *handle);
void vapor_core_string_free(char *ptr);
void vapor_core_bytes_free(uint8_t *ptr, size_t len);

bool vapor_core_apply_snapshot_json(VaporCoreHandle *handle, const char *snapshot_json);
bool vapor_core_apply_event_json(VaporCoreHandle *handle, const char *event_json);
bool vapor_core_set_tasks_json(VaporCoreHandle *handle, const char *tasks_json);
bool vapor_core_set_search_query(VaporCoreHandle *handle, const char *query);

char *vapor_core_project_sessions_json(const char *tasks_json, const char *query, float viewport_width_pt);
char *vapor_core_present_sessions_json(VaporCoreHandle *handle, float viewport_width_pt);
char *vapor_core_evaluate_slot_json(
    VaporCoreHandle *handle,
    const char *slot_id,
    const char *entity_json,
    const char *default_node_json
);
char *vapor_core_evaluate_page_json(
    VaporCoreHandle *handle,
    const char *page_id,
    const char *state_json
);
char *vapor_core_resolve_key_json(const char *key_json);
char *vapor_core_register_ts_plugin(
    VaporCoreHandle *handle,
    const char *plugin_id,
    const char *ts_source
);
uint8_t *vapor_core_generate_procedural_icon_png(
    const char *seed_text,
    const char *accent_hex,
    uint32_t size_px,
    size_t *out_len
);

#ifdef __cplusplus
}
#endif

#endif /* VAPOR_APP_CORE_H */
