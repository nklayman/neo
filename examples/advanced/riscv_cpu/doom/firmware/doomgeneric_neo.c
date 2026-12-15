/*
 * Bare-metal RV32IM DoomGeneric platform driver & entry point.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#include "doomgeneric.h"
#include "m_argv.h"
#include "mmio.h"

pixel_t *DG_ScreenBuffer = NULL;

extern void M_FindResponseFile(void);
extern void D_DoomMain(void);

/* Globals from d_main.c for fast title-screen -> DEMO1 attract transition */
extern int demosequence;
extern int pagetic;

void DG_Init(void) {
}

void DG_DrawFrame(void) {
    /* Direct 8-bit VGA presentation happens in i_video_neo.c:I_FinishUpdate */
}

void DG_SleepMs(uint32_t ms) {
    /* Never busy-wait; the RV32IM harness drives MMIO_TIMER_MS from cycles */
    (void)ms;
}

uint32_t DG_GetTicksMs(void) {
    return MMIO_TIMER_MS;
}

int DG_GetKey(int *pressed, unsigned char *key) {
    uint32_t ev = MMIO_KEY_EVENT;
    if ((ev & KEY_EVENT_VALID) == 0u) {
        return 0;
    }
    *pressed = (ev & KEY_EVENT_PRESSED) ? 1 : 0;
    *key = (unsigned char)(ev & KEY_EVENT_KEYMASK);
    return 1;
}

void DG_SetWindowTitle(const char *title) {
    if (title) {
        printf("[RV32-DOOM] %s\n", title);
    }
}

void doomgeneric_Create(int argc, char **argv) {
    myargc = argc;
    myargv = argv;

    M_FindResponseFile();
    DG_Init();
    D_DoomMain();
}

int main(void) {
    uint32_t wad_size = MMIO_WAD_SIZE;
    uint32_t fb_w = MMIO_FB_WIDTH;
    uint32_t fb_h = MMIO_FB_HEIGHT;

    printf("[RV32-DOOM] Booting bare-metal RV32IM Doom (FB=%ux%u, WAD=%u bytes)\n",
           fb_w, fb_h, wad_size);

    static char *argv[] = {
        "doom",
        "-iwad",
        "freedoom1.wad",
        NULL
    };

    doomgeneric_Create(3, argv);

    /* Shorten title screen wait (~1.0s = 35 tics) so DEMO1 3D gameplay starts quickly */
    if (demosequence == 0 && pagetic > 35) {
        pagetic = 35;
    }

    for (;;) {
        if (demosequence == 0 && pagetic > 35) {
            pagetic = 35;
        }
        doomgeneric_Tick();
    }
}
