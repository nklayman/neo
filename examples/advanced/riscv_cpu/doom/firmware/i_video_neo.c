/*
 * Fast bare-metal 8-bit palettized VGA video backend for RV32IM Doom.
 *
 * Bypasses doomgeneric's 320x200 32-bit pixel expansion loop:
 *   - I_SetPalette writes the 256-entry RGBA8888 (0xFFBBGGRR) palette pointer
 *     to MMIO_PALETTE_ADDR.
 *   - I_FinishUpdate writes I_VideoBuffer (320x200 8-bit indices) directly to
 *     MMIO_FB_PRESENT.
 */

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "config.h"
#include "d_event.h"
#include "d_main.h"
#include "doomgeneric.h"
#include "doomkeys.h"
#include "i_system.h"
#include "i_video.h"
#include "m_argv.h"
#include "tables.h"
#include "v_video.h"
#include "z_zone.h"

#include "mmio.h"

extern void I_GetEvent(void);
extern void I_InitInput(void);

byte *I_VideoBuffer = NULL;
boolean screensaver_mode = false;
boolean screenvisible = true;
float mouse_acceleration = 2.0f;
int mouse_threshold = 10;
int usegamma = 0;
int usemouse = 0;
int fb_scaling = 1;

/* 256 x 4-byte little-endian RGBA (0xFFBBGGRR -> bytes R, G, B, 0xFF) */
static uint32_t pal_rgba[256] __attribute__((aligned(4)));

void I_InitGraphics(void) {
    I_VideoBuffer = (byte *)Z_Malloc(SCREENWIDTH * SCREENHEIGHT, PU_STATIC, NULL);
    memset(I_VideoBuffer, 0, SCREENWIDTH * SCREENHEIGHT);
    screenvisible = true;
    I_InitInput();
    printf("I_InitGraphics: 320x200 8-bit VGA direct MMIO (fb=%p, pal=%p)\n",
           (void *)I_VideoBuffer, (void *)pal_rgba);
}

void I_ShutdownGraphics(void) {
    if (I_VideoBuffer) {
        Z_Free(I_VideoBuffer);
        I_VideoBuffer = NULL;
    }
}

void I_StartFrame(void) {
}

void I_StartTic(void) {
    I_GetEvent();
}

void I_UpdateNoBlit(void) {
}

void I_FinishUpdate(void) {
    /* Present 320x200 8-bit palettized framebuffer directly via MMIO */
    MMIO_FB_PRESENT = (uint32_t)(uintptr_t)I_VideoBuffer;
}

void I_ReadScreen(byte *scr) {
    memcpy(scr, I_VideoBuffer, SCREENWIDTH * SCREENHEIGHT);
}

void I_SetPalette(byte *palette) {
    const byte *gt = gammatable[usegamma];
    for (int i = 0; i < 256; i++) {
        uint32_t r = gt[*palette++];
        uint32_t g = gt[*palette++];
        uint32_t b = gt[*palette++];
        pal_rgba[i] = 0xFF000000u | (b << 16) | (g << 8) | r;
    }
    MMIO_PALETTE_ADDR = (uint32_t)(uintptr_t)pal_rgba;
}

int I_GetPaletteIndex(int r, int g, int b) {
    int best = 0;
    int best_diff = 0x7fffffff;
    for (int i = 0; i < 256; i++) {
        uint32_t c = pal_rgba[i];
        int cr = (int)(c & 0xFFu);
        int cg = (int)((c >> 8) & 0xFFu);
        int cb = (int)((c >> 16) & 0xFFu);
        int dr = r - cr;
        int dg = g - cg;
        int db = b - cb;
        int diff = dr * dr + dg * dg + db * db;
        if (diff < best_diff) {
            best = i;
            best_diff = diff;
            if (diff == 0) break;
        }
    }
    return best;
}

void I_BeginRead(void) {}
void I_EndRead(void) {}
void I_SetWindowTitle(char *title) { DG_SetWindowTitle(title); }
void I_GraphicsCheckCommandLine(void) {}
void I_SetGrabMouseCallback(grabmouse_callback_t func) { (void)func; }
void I_EnableLoadingDisk(void) {}
void I_BindVideoVariables(void) {}
void I_DisplayFPSDots(boolean dots_on) { (void)dots_on; }
void I_CheckIsScreensaver(void) {}
