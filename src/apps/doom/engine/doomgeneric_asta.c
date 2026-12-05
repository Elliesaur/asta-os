// Asta's platform layer for doomgeneric (GPL-2.0, like the engine).
//
// The engine is a plain program driven by asta-doom (the window):
//   - frames and sound go out on the stdout it was started with, as messages:
//     'F' and a frame, exactly DOOMGENERIC_RESX * DOOMGENERIC_RESY pixels,
//     4 bytes each (XRGB, little endian); or 'S', a 4-byte little-endian
//     length, and that many bytes of 16-bit stereo sound (sound_asta.c);
//   - keys come in on stdin, two bytes per event: pressed (0/1), then Doom's key code;
//   - the engine's own messages go to stderr (stdout is moved there at start).

#include "doomgeneric.h"
#include "doomkeys.h"

#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int frame_fd = -1;
static unsigned char keybuf[512];
static size_t keylen = 0;
static size_t keypos = 0;

void DG_Init(void)
{
    signal(SIGPIPE, SIG_IGN);
    frame_fd = dup(1);
    dup2(2, 1); // printf now goes to stderr, never into the frame stream
    int flags = fcntl(0, F_GETFL);
    fcntl(0, F_SETFL, flags | O_NONBLOCK);
}

static void send_all(const void *data, size_t left)
{
    const unsigned char *p = data;
    while (left > 0) {
        ssize_t n = write(frame_fd, p, left);
        if (n < 0 && errno == EINTR)
            continue;
        if (n <= 0)
            exit(0); // the window is gone
        p += n;
        left -= (size_t)n;
    }
}

void DG_DrawFrame(void)
{
    send_all("F", 1);
    send_all(DG_ScreenBuffer, (size_t)DOOMGENERIC_RESX * DOOMGENERIC_RESY * 4);
}

void DG_SendSound(const int16_t *samples, size_t frames)
{
    uint32_t bytes = (uint32_t)(frames * 4);
    unsigned char head[5] = { 'S', bytes & 0xff, (bytes >> 8) & 0xff, (bytes >> 16) & 0xff, bytes >> 24 };
    send_all(head, sizeof head);
    send_all(samples, bytes);
}

void DG_SleepMs(uint32_t ms)
{
    struct timespec ts = { ms / 1000, (long)(ms % 1000) * 1000000L };
    while (nanosleep(&ts, &ts) < 0 && errno == EINTR) {
    }
}

uint32_t DG_GetTicksMs(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint32_t)(ts.tv_sec * 1000 + ts.tv_nsec / 1000000);
}

int DG_GetKey(int *pressed, unsigned char *key)
{
    if (keylen - keypos < 2) {
        if (keypos > 0) {
            memmove(keybuf, keybuf + keypos, keylen - keypos);
            keylen -= keypos;
            keypos = 0;
        }
        ssize_t n = read(0, keybuf + keylen, sizeof keybuf - keylen);
        if (n == 0)
            exit(0); // the window closed our stdin
        if (n > 0)
            keylen += (size_t)n;
    }
    if (keylen - keypos < 2)
        return 0;
    *pressed = keybuf[keypos] != 0;
    *key = keybuf[keypos + 1];
    keypos += 2;
    return 1;
}

void DG_SetWindowTitle(const char *title)
{
    (void)title;
}

int main(int argc, char **argv)
{
    doomgeneric_Create(argc, argv);
    for (;;)
        doomgeneric_Tick();
    return 0;
}
