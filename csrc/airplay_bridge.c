#include <pthread.h>
#include <stdbool.h>
#include <stdlib.h>
#include <string.h>
#include <sys/select.h>
#include <stdio.h>
#include <unistd.h>

#include "airplay_bridge.h"
#include "raop.h"
#include "dnssd.h"
#include "logger.h"

struct ap_server_s {
    ap_callbacks cb;
    raop_t *raop;
    dnssd_t *dnssd;
    char *password;
    int security_mode;
    int hls;
    unsigned short port;
    pthread_t worker;
    bool worker_started;
    pthread_mutex_t lock;
    volatile bool stopping;
    volatile bool reset_httpd;
    volatile bool drop_connections;
    volatile bool destroy_hls;
    int open_connections;
};

static void request_reset(ap_server *s, bool httpd, bool drop, bool hls) {
    pthread_mutex_lock(&s->lock);
    if (httpd) s->reset_httpd = true;
    if (drop) s->drop_connections = true;
    if (hls) s->destroy_hls = true;
    pthread_mutex_unlock(&s->lock);
}

static void cb_log(void *cls, int level, const char *msg) {
    ap_server *s = cls;
    if (s->cb.log) s->cb.log(s->cb.ctx, level, msg);
}

static void cb_conn_init(void *cls) {
    ap_server *s = cls;
    s->open_connections++;
    if (s->cb.connections) s->cb.connections(s->cb.ctx, s->open_connections);
}

static void cb_conn_destroy(void *cls) {
    ap_server *s = cls;
    if (s->open_connections > 0) s->open_connections--;
    if (s->cb.connections) s->cb.connections(s->cb.ctx, s->open_connections);
}

static void cb_conn_feedback(void *cls) {
    (void) cls;
}

static void cb_conn_reset(void *cls, int reason) {
    ap_server *s = cls;
    if (s->cb.session_reset) s->cb.session_reset(s->cb.ctx, 100 + reason);
    request_reset(s, true, true, false);
}

static void cb_video_reset(void *cls, reset_type_t type) {
    ap_server *s = cls;
    switch (type) {
    case RESET_TYPE_NOHOLD:
    case RESET_TYPE_HLS_SHUTDOWN:
        request_reset(s, false, false, true);
        break;
    default:
        break;
    }
    if (s->cb.session_reset) s->cb.session_reset(s->cb.ctx, (int) type);
}

static void cb_audio_process(void *cls, raop_ntp_t *ntp, audio_decode_struct *data) {
    ap_server *s = cls;
    (void) ntp;
    if (s->cb.audio) {
        s->cb.audio(s->cb.ctx, data->ct, data->data, data->data_len, data->ntp_time_remote, data->seqnum);
    }
}

static void cb_video_process(void *cls, raop_ntp_t *ntp, video_decode_struct *data) {
    ap_server *s = cls;
    (void) ntp;
    if (s->cb.video) {
        s->cb.video(s->cb.ctx, data->data, data->data_len, data->is_h265 ? 1 : 0, data->ntp_time_remote);
    }
}

static void cb_video_pause(void *cls) {
    (void) cls;
}

static void cb_video_resume(void *cls) {
    (void) cls;
}

static int cb_video_set_codec_and_size(void *cls, video_codec_t codec, unsigned short width_source,
                                       unsigned short height_source, unsigned short x_offset,
                                       unsigned short y_offset, unsigned short width, unsigned short height) {
    ap_server *s = cls;
    (void) x_offset;
    (void) y_offset;
    if (s->cb.video_size) {
        s->cb.video_size(s->cb.ctx, codec == VIDEO_CODEC_H265, width_source, height_source, width, height);
    }
    return 0;
}

static void cb_audio_flush(void *cls) {
    ap_server *s = cls;
    if (s->cb.audio_flush) s->cb.audio_flush(s->cb.ctx);
}

static void cb_video_flush(void *cls) {
    ap_server *s = cls;
    if (s->cb.video_flush) s->cb.video_flush(s->cb.ctx);
}

static double cb_audio_set_client_volume(void *cls) {
    (void) cls;
    return 0.0;
}

static void cb_audio_set_volume(void *cls, float volume) {
    ap_server *s = cls;
    if (s->cb.volume) s->cb.volume(s->cb.ctx, volume);
}

static void cb_audio_set_metadata(void *cls, const void *buffer, int buflen) {
    ap_server *s = cls;
    if (s->cb.metadata && buffer && buflen > 0) s->cb.metadata(s->cb.ctx, buffer, buflen);
}

static void cb_audio_set_coverart(void *cls, const void *buffer, int buflen) {
    ap_server *s = cls;
    if (s->cb.coverart) s->cb.coverart(s->cb.ctx, buffer, buffer ? buflen : 0);
}

static void cb_audio_stop_coverart_rendering(void *cls) {
    ap_server *s = cls;
    if (s->cb.coverart) s->cb.coverart(s->cb.ctx, NULL, 0);
}

static void cb_audio_remote_control_id(void *cls, const char *dacp_id, const char *active_remote_header) {
    (void) cls;
    (void) dacp_id;
    (void) active_remote_header;
}

static void cb_audio_set_progress(void *cls, uint32_t *start, uint32_t *curr, uint32_t *end) {
    ap_server *s = cls;
    if (s->cb.progress) s->cb.progress(s->cb.ctx, *start, *curr, *end);
}

static void cb_audio_get_format(void *cls, unsigned char *ct, unsigned short *spf, bool *using_screen,
                                bool *is_media, uint64_t *audio_format) {
    ap_server *s = cls;
    (void) is_media;
    (void) audio_format;
    if (s->cb.audio_format) s->cb.audio_format(s->cb.ctx, *ct, *spf, *using_screen ? 1 : 0);
}

static void cb_mirror_video_running(void *cls, bool is_running) {
    ap_server *s = cls;
    if (s->cb.mirror_running) s->cb.mirror_running(s->cb.ctx, is_running ? 1 : 0);
}

static void cb_report_client_request(void *cls, char *deviceid, char *model, char *name, bool *admit) {
    ap_server *s = cls;
    *admit = true;
    if (s->cb.client_request) {
        *admit = s->cb.client_request(s->cb.ctx, deviceid ? deviceid : "", model ? model : "", name ? name : "") != 0;
    }
}

static void cb_display_pin(void *cls, char *pin) {
    ap_server *s = cls;
    if (s->cb.pin) s->cb.pin(s->cb.ctx, pin);
}

static void cb_register_client(void *cls, const char *device_id, const char *pk_str, const char *name) {
    (void) cls;
    (void) device_id;
    (void) pk_str;
    (void) name;
}

static bool cb_check_register(void *cls, const char *pk_str) {
    (void) cls;
    (void) pk_str;
    return true;
}

static const char *cb_passwd(void *cls, int *len) {
    ap_server *s = cls;
    switch (s->security_mode) {
    case 1:
        *len = -2;
        return NULL;
    case 2:
        *len = s->password ? (int) strlen(s->password) : 0;
        return s->password;
    case 3:
        *len = -1;
        return NULL;
    default:
        *len = 0;
        return NULL;
    }
}

static void cb_export_dacp(void *cls, const char *active_remote, const char *dacp_id) {
    (void) cls;
    (void) active_remote;
    (void) dacp_id;
}

static void cb_on_video_play(void *cls, const char *location, const float start_position) {
    ap_server *s = cls;
    if (s->cb.hls_play) s->cb.hls_play(s->cb.ctx, location, start_position);
}

static void cb_on_video_scrub(void *cls, const float position) {
    ap_server *s = cls;
    if (s->cb.hls_scrub) s->cb.hls_scrub(s->cb.ctx, position);
}

static void cb_on_video_rate(void *cls, const float rate) {
    ap_server *s = cls;
    if (s->cb.hls_rate) s->cb.hls_rate(s->cb.ctx, rate);
}

static void cb_on_video_stop(void *cls) {
    ap_server *s = cls;
    if (s->cb.hls_stop) s->cb.hls_stop(s->cb.ctx);
}

static void cb_on_video_acquire_playback_info(void *cls, playback_info_t *info) {
    ap_server *s = cls;
    double duration = 0.0, position = 0.0;
    float rate = 0.0f;
    if (s->cb.hls_info) s->cb.hls_info(s->cb.ctx, &duration, &position, &rate);
    info->duration = duration;
    info->position = position;
    info->rate = rate;
    info->seek_start = 0.0;
    info->seek_duration = duration;
    info->ready_to_play = true;
    info->playback_buffer_empty = false;
    info->playback_buffer_full = true;
    info->playback_likely_to_keep_up = true;
}

static float cb_on_video_playlist_remove(void *cls) {
    ap_server *s = cls;
    double duration = 0.0, position = 0.0;
    float rate = 0.0f;
    if (s->cb.hls_info) s->cb.hls_info(s->cb.ctx, &duration, &position, &rate);
    return (float) position;
}

static void cb_get_custom_profile(void *cls, const char **custom_profile) {
    (void) cls;
    *custom_profile = NULL;
}

static void configure_features(dnssd_t *dnssd, int hls) {
    static const int enabled[] = {1, 2, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 25, 27, 28, 30};
    for (int bit = 0; bit < 64; bit++) {
        dnssd_set_airplay_features(dnssd, bit, 0);
    }
    for (size_t i = 0; i < sizeof(enabled) / sizeof(enabled[0]); i++) {
        dnssd_set_airplay_features(dnssd, enabled[i], 1);
    }
    dnssd_set_airplay_features(dnssd, 0, hls ? 1 : 0);
    dnssd_set_airplay_features(dnssd, 4, hls ? 1 : 0);
}

static void process_resets(ap_server *s) {
    bool httpd, drop, hls;
    pthread_mutex_lock(&s->lock);
    httpd = s->reset_httpd;
    drop = s->drop_connections;
    hls = s->destroy_hls;
    s->reset_httpd = false;
    s->drop_connections = false;
    s->destroy_hls = false;
    pthread_mutex_unlock(&s->lock);

    if (hls) {
        raop_destroy_airplay_video(s->raop, -1);
        raop_remove_hls_connections(s->raop);
    }
    if (httpd) {
        raop_stop_httpd(s->raop);
    }
    if (drop) {
        raop_remove_known_connections(s->raop);
    }
    if (httpd) {
        unsigned short port = s->port;
        raop_start_httpd(s->raop, &port);
        raop_set_port(s->raop, port);
        s->port = port;
    }
}

static void *worker_main(void *arg) {
    ap_server *s = arg;
    const int services[2] = {DNSSD_SERVICE_RAOP, DNSSD_SERVICE_AIRPLAY};
    while (!s->stopping) {
        fd_set fds;
        FD_ZERO(&fds);
        int maxfd = -1;
        int fd_for[2] = {-1, -1};
        for (int i = 0; i < 2; i++) {
            fd_for[i] = dnssd_get_service_fd(s->dnssd, services[i]);
            if (fd_for[i] >= 0) {
                FD_SET(fd_for[i], &fds);
                if (fd_for[i] > maxfd) maxfd = fd_for[i];
            }
        }
        struct timeval tv = {0, 200000};
        int ready = select(maxfd + 1, maxfd >= 0 ? &fds : NULL, NULL, NULL, &tv);
        if (ready > 0) {
            for (int i = 0; i < 2; i++) {
                if (fd_for[i] >= 0 && FD_ISSET(fd_for[i], &fds)) {
                    dnssd_process_service(s->dnssd, services[i]);
                }
            }
        }
        if (!s->stopping) {
            process_resets(s);
        }
    }
    return NULL;
}

ap_server *ap_server_start(const ap_config *config, const ap_callbacks *callbacks, int *error) {
    *error = 0;
    ap_server *s = calloc(1, sizeof(ap_server));
    if (!s) {
        *error = 1;
        return NULL;
    }
    s->cb = *callbacks;
    s->security_mode = config->security_mode;
    s->hls = config->hls;
    s->password = config->password ? strdup(config->password) : NULL;
    pthread_mutex_init(&s->lock, NULL);

    unsigned char pin_pw = (unsigned char) (config->security_mode < 0 ? 0 : config->security_mode);
    int dnssd_error = 0;
    s->dnssd = dnssd_init(config->name, (int) strlen(config->name), (const char *) config->hw_addr,
                          config->hw_addr_len, pin_pw, &dnssd_error);
    if (dnssd_error || !s->dnssd) {
        *error = 10 + dnssd_error;
        ap_server_stop(s);
        return NULL;
    }
    configure_features(s->dnssd, config->hls);

    raop_callbacks_t cbs;
    memset(&cbs, 0, sizeof(cbs));
    cbs.cls = s;
    cbs.audio_process = cb_audio_process;
    cbs.video_process = cb_video_process;
    cbs.video_pause = cb_video_pause;
    cbs.video_resume = cb_video_resume;
    cbs.conn_feedback = cb_conn_feedback;
    cbs.conn_reset = cb_conn_reset;
    cbs.video_reset = cb_video_reset;
    cbs.video_set_codec_and_size = cb_video_set_codec_and_size;
    cbs.conn_init = cb_conn_init;
    cbs.conn_destroy = cb_conn_destroy;
    cbs.audio_flush = cb_audio_flush;
    cbs.video_flush = cb_video_flush;
    cbs.audio_set_client_volume = cb_audio_set_client_volume;
    cbs.audio_set_volume = cb_audio_set_volume;
    cbs.audio_set_metadata = cb_audio_set_metadata;
    cbs.audio_set_coverart = cb_audio_set_coverart;
    cbs.audio_stop_coverart_rendering = cb_audio_stop_coverart_rendering;
    cbs.audio_remote_control_id = cb_audio_remote_control_id;
    cbs.audio_set_progress = cb_audio_set_progress;
    cbs.audio_get_format = cb_audio_get_format;
    cbs.mirror_video_running = cb_mirror_video_running;
    cbs.report_client_request = cb_report_client_request;
    cbs.display_pin = cb_display_pin;
    cbs.register_client = cb_register_client;
    cbs.check_register = cb_check_register;
    cbs.passwd = cb_passwd;
    cbs.export_dacp = cb_export_dacp;
    cbs.on_video_play = cb_on_video_play;
    cbs.on_video_scrub = cb_on_video_scrub;
    cbs.on_video_rate = cb_on_video_rate;
    cbs.on_video_stop = cb_on_video_stop;
    cbs.on_video_acquire_playback_info = cb_on_video_acquire_playback_info;
    cbs.on_video_playlist_remove = cb_on_video_playlist_remove;
    cbs.get_custom_profile = cb_get_custom_profile;

    s->raop = raop_init(&cbs);
    if (!s->raop) {
        *error = 2;
        ap_server_stop(s);
        return NULL;
    }
    raop_set_log_callback(s->raop, cb_log, s);
    raop_set_log_level(s->raop, config->log_level);

    char device_id[18];
    const unsigned char *hw = config->hw_addr;
    snprintf(device_id, sizeof(device_id), "%02X:%02X:%02X:%02X:%02X:%02X", hw[0], hw[1], hw[2], hw[3], hw[4], hw[5]);
    if (raop_init2(s->raop, 1, device_id, config->keyfile)) {
        *error = 3;
        ap_server_stop(s);
        return NULL;
    }

    if (config->width) raop_set_plist(s->raop, "width", config->width);
    if (config->height) raop_set_plist(s->raop, "height", config->height);
    if (config->fps) {
        raop_set_plist(s->raop, "refreshRate", config->fps);
        raop_set_plist(s->raop, "maxFPS", config->fps);
    }
    if (config->security_mode == 1) raop_set_plist(s->raop, "pin", 0);
    if (config->hls) raop_set_plist(s->raop, "hls", 1);

    unsigned short tcp[3] = {0, 0, 0};
    unsigned short udp[3] = {0, 0, 0};
    raop_set_tcp_ports(s->raop, tcp);
    raop_set_udp_ports(s->raop, udp);

    unsigned short port = raop_get_port(s->raop);
    if (raop_start_httpd(s->raop, &port) < 0) {
        *error = 4;
        ap_server_stop(s);
        return NULL;
    }
    raop_set_port(s->raop, port);
    s->port = port;
    if (config->hls) raop_set_lang(s->raop, "en", "", "en");
    raop_set_dnssd(s->raop, s->dnssd);

    if (dnssd_register_raop(s->dnssd, port) || dnssd_register_airplay(s->dnssd, port)) {
        *error = 5;
        ap_server_stop(s);
        return NULL;
    }

    if (pthread_create(&s->worker, NULL, worker_main, s) == 0) {
        s->worker_started = true;
    }
    return s;
}

unsigned short ap_server_port(ap_server *server) {
    return server ? server->port : 0;
}

void ap_server_disconnect_all(ap_server *server) {
    if (server) request_reset(server, true, true, true);
}

void ap_server_hls_finished(ap_server *server) {
    if (server && server->raop) raop_handle_eos(server->raop);
}

void ap_server_stop(ap_server *s) {
    if (!s) return;
    s->stopping = true;
    if (s->worker_started) {
        pthread_join(s->worker, NULL);
    }
    if (s->dnssd) {
        dnssd_unregister_raop(s->dnssd);
        dnssd_unregister_airplay(s->dnssd);
    }
    if (s->raop) {
        raop_destroy(s->raop);
    }
    if (s->dnssd) {
        dnssd_destroy(s->dnssd);
    }
    pthread_mutex_destroy(&s->lock);
    free(s->password);
    free(s);
}
