#ifndef BLK_H264_DECODER_H
#define BLK_H264_DECODER_H

#include <stddef.h>
#include <stdint.h>

typedef struct blk_h264 blk_h264;

// Returns NULL if libavcodec has no H.264 decoder or cannot open it.
blk_h264 *blk_h264_new(void);
void blk_h264_free(blk_h264 *d);

// Sends one Annex B access unit. Returns 0 or a negative FFmpeg error.
int blk_h264_send(blk_h264 *d, const uint8_t *data, size_t len);

// Takes the next decoded frame, if any. Returns 0 when there is none, 1 for a
// frame, 2 for a frame converted to RGBA (when want_rgba), or a negative
// FFmpeg error.
int blk_h264_receive(blk_h264 *d, int want_rgba);

// The last RGBA frame, tightly packed (stride = width * 4).
const uint8_t *blk_h264_rgba(const blk_h264 *d, int *width, int *height);

void blk_h264_error(int code, char *buf, size_t len);

#endif
