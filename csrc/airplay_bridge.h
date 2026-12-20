#ifndef AIRPLAY_BRIDGE_H
#define AIRPLAY_BRIDGE_H

#include <stdint.h>

typedef struct ap_server_s ap_server;

typedef struct {
    void *ctx;
    void (*log)(void *ctx, int level, const char *msg);
    void (*connections)(void *ctx, int open_connections);
    int (*client_request)(void *ctx, const char *device_id, const char *model, const char *name);
    void (*pin)(void *ctx, const char *pin);
    void (*video_size)(void *ctx, int is_h265, int width_source, int height_source, int width, int height);
    void (*video)(void *ctx, const unsigned char *data, int len, int is_h265, uint64_t ntp_remote);
    void (*video_flush)(void *ctx);
    void (*mirror_running)(void *ctx, int running);
    void (*audio_format)(void *ctx, int ct, int spf, int using_screen);
    void (*audio)(void *ctx, int ct, const unsigned char *data, int len, uint64_t ntp_remote, unsigned short seqnum);
    void (*audio_flush)(void *ctx);
    void (*volume)(void *ctx, float db);
    void (*metadata)(void *ctx, const unsigned char *data, int len);
    void (*coverart)(void *ctx, const unsigned char *data, int len);
    void (*progress)(void *ctx, uint32_t start, uint32_t curr, uint32_t end);
    void (*session_reset)(void *ctx, int kind);
    void (*hls_play)(void *ctx, const char *location, float start_position);
    void (*hls_stop)(void *ctx);
    void (*hls_rate)(void *ctx, float rate);
    void (*hls_scrub)(void *ctx, float position);
    void (*hls_info)(void *ctx, double *duration, double *position, float *rate);
} ap_callbacks;

typedef struct {
    const char *name;
    const unsigned char *hw_addr;
    int hw_addr_len;
    const char *keyfile;
    int width;
    int height;
    int fps;
    int security_mode;
    const char *password;
    int hls;
    int log_level;
} ap_config;

ap_server *ap_server_start(const ap_config *config, const ap_callbacks *callbacks, int *error);
unsigned short ap_server_port(ap_server *server);
void ap_server_disconnect_all(ap_server *server);
void ap_server_hls_finished(ap_server *server);
void ap_server_stop(ap_server *server);

#endif
