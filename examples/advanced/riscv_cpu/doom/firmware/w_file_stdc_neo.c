/*
 * Zero-copy memory-mapped WAD ROM backend for RV32IM Doom.
 *
 * Maps the WAD ROM window at 0x1000_0000 (length MMIO_WAD_SIZE) directly into
 * wad_file_t.mapped so W_CacheLumpNum() accesses WAD lumps in place with zero
 * memcpy and zero Zone RAM pressure.
 */

#include <stdio.h>
#include <string.h>

#include "m_misc.h"
#include "w_file.h"
#include "z_zone.h"

#include "mmio.h"

typedef struct {
    wad_file_t wad;
    FILE *fstream;
} stdc_wad_file_t;

extern wad_file_class_t stdc_wad_file;

static wad_file_t *W_StdC_OpenFile(char *path) {
    FILE *fstream = fopen(path, "rb");
    if (fstream == NULL) {
        return NULL;
    }

    stdc_wad_file_t *result = Z_Malloc(sizeof(stdc_wad_file_t), PU_STATIC, 0);
    result->wad.file_class = &stdc_wad_file;
    result->wad.mapped = (byte *)(uintptr_t)WAD_ROM_BASE;
    result->wad.length = (unsigned int)MMIO_WAD_SIZE;
    result->fstream = fstream;

    return &result->wad;
}

static void W_StdC_CloseFile(wad_file_t *wad) {
    stdc_wad_file_t *stdc_wad = (stdc_wad_file_t *)wad;
    fclose(stdc_wad->fstream);
    Z_Free(stdc_wad);
}

static size_t W_StdC_Read(wad_file_t *wad, unsigned int offset,
                          void *buffer, size_t buffer_len) {
    if (offset >= wad->length) {
        return 0;
    }
    size_t avail = (size_t)(wad->length - offset);
    size_t n = buffer_len < avail ? buffer_len : avail;
    memcpy(buffer, wad->mapped + offset, n);
    return n;
}

wad_file_class_t stdc_wad_file = {
    W_StdC_OpenFile,
    W_StdC_CloseFile,
    W_StdC_Read,
};
