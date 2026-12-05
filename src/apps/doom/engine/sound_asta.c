// Asta's sound effects for doomgeneric (GPL-2.0, like the engine).
//
// The engine mixes the game's sound effects itself (each one 8-bit PCM in
// the WAD, at its own rate) into 16-bit stereo at the rate asta-doom asks
// for in DOOM_SOUND_RATE, and sends it on the same stream as the frames
// (DG_SendSound in doomgeneric_asta.c); asta-doom plays it. Without
// DOOM_SOUND_RATE there's no sound. Music (MUS, played on an OPL synth in
// the original) isn't played.

#include "doomfeatures.h"
#include "doomtype.h"
#include "i_sound.h"
#include "deh_str.h"
#include "m_misc.h"
#include "w_wad.h"
#include "z_zone.h"

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

void DG_SendSound(const int16_t *samples, size_t frames);

#define CHANNELS 16
// Mix this far ahead of the clock, so a late tic doesn't starve the card.
#define LEAD_MS 60

int use_libsamplerate = 0;
float libsamplerate_scale = 0.65f;

typedef struct {
    const uint8_t *data;   // unsigned 8-bit samples
    uint32_t length;       // samples
    uint32_t pos;          // 16.16 fixed point
    uint32_t step;         // 16.16: sample rate / output rate
    int left, right;       // 0..127
    boolean playing;
} channel_t;

static channel_t channels[CHANNELS];
static int rate = 0;
static boolean prefix = true;
static uint64_t produced = 0;   // frames sent since start
static uint64_t start_ms = 0;

static uint64_t now_ms(void)
{
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000 + (uint64_t)ts.tv_nsec / 1000000;
}

static boolean Init(boolean use_sfx_prefix)
{
    const char *r = getenv("DOOM_SOUND_RATE");
    rate = r ? atoi(r) : 0;
    if (rate < 8000 || rate > 192000) {
        rate = 0;
        return false;
    }
    prefix = use_sfx_prefix;
    memset(channels, 0, sizeof channels);
    start_ms = now_ms();
    produced = 0;
    return true;
}

static void Shutdown(void)
{
    rate = 0;
}

static int GetSfxLumpNum(sfxinfo_t *sfx)
{
    char name[9];
    if (sfx->link != NULL)
        sfx = sfx->link;
    if (prefix)
        M_snprintf(name, sizeof name, "ds%s", DEH_String(sfx->name));
    else
        M_StringCopy(name, DEH_String(sfx->name), sizeof name);
    return W_CheckNumForName(name);
}

static void SetVolume(channel_t *c, int vol, int sep)
{
    // sep: 0 (left) .. 254 (right); vol: 0..127.
    c->left = vol * (254 - sep) / 254;
    c->right = vol * sep / 254;
}

static void UpdateSoundParams(int channel, int vol, int sep)
{
    if (channel >= 0 && channel < CHANNELS)
        SetVolume(&channels[channel], vol, sep);
}

// The DMX sound format: 3, rate, length, 16 bytes of padding, the samples, 16 more.
static int StartSound(sfxinfo_t *sfx, int channel, int vol, int sep)
{
    if (rate == 0 || channel < 0 || channel >= CHANNELS || sfx->lumpnum < 0)
        return -1;
    int lumplen = W_LumpLength(sfx->lumpnum);
    const uint8_t *d = W_CacheLumpNum(sfx->lumpnum, PU_STATIC);
    if (lumplen < 8 || d[0] != 3 || d[1] != 0)
        return -1;
    uint32_t srate = (uint32_t)d[2] | ((uint32_t)d[3] << 8);
    uint32_t length = (uint32_t)d[4] | ((uint32_t)d[5] << 8) | ((uint32_t)d[6] << 16) | ((uint32_t)d[7] << 24);
    if (srate == 0 || length <= 48 || length > (uint32_t)lumplen - 8)
        return -1;
    channel_t *c = &channels[channel];
    c->data = d + 8 + 16;
    c->length = length - 32;
    c->pos = 0;
    c->step = (uint32_t)(((uint64_t)srate << 16) / (uint32_t)rate);
    SetVolume(c, vol, sep);
    c->playing = true;
    return channel;
}

static void StopSound(int channel)
{
    if (channel >= 0 && channel < CHANNELS)
        channels[channel].playing = false;
}

static boolean SoundIsPlaying(int channel)
{
    return channel >= 0 && channel < CHANNELS && channels[channel].playing;
}

// Mix up to the clock (plus the lead) and send it.
static void Update(void)
{
    if (rate == 0)
        return;
    uint64_t target = (now_ms() - start_ms + LEAD_MS) * (uint64_t)rate / 1000;
    if (target <= produced)
        return;
    // After a long stall, don't send a burst: start again from the clock.
    if (target - produced > (uint64_t)rate / 4)
        produced = target - (uint64_t)rate * LEAD_MS / 1000;
    static int16_t out[2 * 4096];
    while (produced < target) {
        size_t frames = target - produced;
        if (frames > 4096)
            frames = 4096;
        for (size_t i = 0; i < frames; i++) {
            int32_t l = 0, r = 0;
            for (int ch = 0; ch < CHANNELS; ch++) {
                channel_t *c = &channels[ch];
                if (!c->playing)
                    continue;
                uint32_t at = c->pos >> 16;
                if (at >= c->length) {
                    c->playing = false;
                    continue;
                }
                int32_t s = ((int32_t)c->data[at] - 128) << 8;
                l += s * c->left / 127;
                r += s * c->right / 127;
                c->pos += c->step;
            }
            // Several loud effects at once: halve, then clip.
            l /= 2;
            r /= 2;
            out[2 * i] = (int16_t)(l > 32767 ? 32767 : l < -32768 ? -32768 : l);
            out[2 * i + 1] = (int16_t)(r > 32767 ? 32767 : r < -32768 ? -32768 : r);
        }
        DG_SendSound(out, frames);
        produced += frames;
    }
}

static void CacheSounds(sfxinfo_t *sounds, int num_sounds)
{
    (void)sounds;
    (void)num_sounds;
}

static snddevice_t devices[] = { SNDDEVICE_SB, SNDDEVICE_PAS, SNDDEVICE_GUS, SNDDEVICE_WAVEBLASTER, SNDDEVICE_SOUNDCANVAS, SNDDEVICE_AWE32 };

sound_module_t DG_sound_module = {
    devices, sizeof devices / sizeof devices[0],
    Init, Shutdown, GetSfxLumpNum, Update, UpdateSoundParams,
    StartSound, StopSound, SoundIsPlaying, CacheSounds,
};

// No music.
static boolean MusicInit(void) { return false; }
static void MusicShutdown(void) {}
static void MusicVolume(int v) { (void)v; }
static void MusicPause(void) {}
static void MusicResume(void) {}
static void *MusicRegister(void *data, int len) { (void)data; (void)len; return NULL; }
static void MusicUnregister(void *h) { (void)h; }
static void MusicPlay(void *h, boolean loop) { (void)h; (void)loop; }
static void MusicStop(void) {}
static boolean MusicPlaying(void) { return false; }

music_module_t DG_music_module = {
    devices, sizeof devices / sizeof devices[0],
    MusicInit, MusicShutdown, MusicVolume, MusicPause, MusicResume,
    MusicRegister, MusicUnregister, MusicPlay, MusicStop, MusicPlaying, NULL,
};

void I_InitTimidityConfig(void)
{
}
