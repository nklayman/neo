#include <assert.h>
#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <math.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>

#include "mmio.h"

extern void _halt(void) __attribute__((noreturn));
extern uint8_t _end[];

int errno = 0;

/* ========================================================================= */
/* UART output                                                               */
/* ========================================================================= */

static inline void uart_putc(int c) {
    MMIO_UART_TX = (uint32_t)(uint8_t)c;
}

static void uart_puts_raw(const char *s) {
    while (*s) {
        uart_putc((unsigned char)*s++);
    }
}

/* ========================================================================= */
/* Fast, strictly-aligned memory routines                                    */
/* ========================================================================= */

void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;

    if (n >= 16 && (((uintptr_t)d & 3u) == ((uintptr_t)s & 3u))) {
        while ((uintptr_t)d & 3u) {
            *d++ = *s++;
            n--;
        }
        uint32_t *dw = (uint32_t *)d;
        const uint32_t *sw = (const uint32_t *)s;
        while (n >= 16) {
            uint32_t v0 = sw[0];
            uint32_t v1 = sw[1];
            uint32_t v2 = sw[2];
            uint32_t v3 = sw[3];
            dw[0] = v0;
            dw[1] = v1;
            dw[2] = v2;
            dw[3] = v3;
            dw += 4;
            sw += 4;
            n -= 16;
        }
        while (n >= 4) {
            *dw++ = *sw++;
            n -= 4;
        }
        d = (uint8_t *)dw;
        s = (const uint8_t *)sw;
    }
    while (n--) {
        *d++ = *s++;
    }
    return dst;
}

void *memmove(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;

    if (d == s || n == 0) {
        return dst;
    }
    if (d < s || d >= s + n) {
        return memcpy(dst, src, n);
    }

    d += n;
    s += n;
    if (n >= 16 && (((uintptr_t)d & 3u) == ((uintptr_t)s & 3u))) {
        while ((uintptr_t)d & 3u) {
            *--d = *--s;
            n--;
        }
        uint32_t *dw = (uint32_t *)d;
        const uint32_t *sw = (const uint32_t *)s;
        while (n >= 4) {
            *--dw = *--sw;
            n -= 4;
        }
        d = (uint8_t *)dw;
        s = (const uint8_t *)sw;
    }
    while (n--) {
        *--d = *--s;
    }
    return dst;
}

void *memset(void *dst, int c, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    uint8_t b = (uint8_t)c;

    if (n >= 16) {
        while ((uintptr_t)d & 3u) {
            *d++ = b;
            n--;
        }
        uint32_t w = (uint32_t)b;
        w |= w << 8;
        w |= w << 16;
        uint32_t *dw = (uint32_t *)d;
        while (n >= 16) {
            dw[0] = w;
            dw[1] = w;
            dw[2] = w;
            dw[3] = w;
            dw += 4;
            n -= 16;
        }
        while (n >= 4) {
            *dw++ = w;
            n -= 4;
        }
        d = (uint8_t *)dw;
    }
    while (n--) {
        *d++ = b;
    }
    return dst;
}

int memcmp(const void *a, const void *b, size_t n) {
    const uint8_t *pa = (const uint8_t *)a;
    const uint8_t *pb = (const uint8_t *)b;
    while (n--) {
        if (*pa != *pb) {
            return (int)*pa - (int)*pb;
        }
        pa++;
        pb++;
    }
    return 0;
}

void *memchr(const void *s, int c, size_t n) {
    const uint8_t *p = (const uint8_t *)s;
    uint8_t ch = (uint8_t)c;
    while (n--) {
        if (*p == ch) {
            return (void *)p;
        }
        p++;
    }
    return NULL;
}

/* ========================================================================= */
/* String routines                                                           */
/* ========================================================================= */

size_t strlen(const char *s) {
    const char *p = s;
    while (*p) p++;
    return (size_t)(p - s);
}

size_t strnlen(const char *s, size_t maxlen) {
    size_t i = 0;
    while (i < maxlen && s[i]) i++;
    return i;
}

char *strcpy(char *dst, const char *src) {
    char *d = dst;
    while ((*d++ = *src++) != '\0') {}
    return dst;
}

char *strncpy(char *dst, const char *src, size_t n) {
    size_t i = 0;
    for (; i < n && src[i]; i++) {
        dst[i] = src[i];
    }
    for (; i < n; i++) {
        dst[i] = '\0';
    }
    return dst;
}

char *strcat(char *dst, const char *src) {
    char *d = dst + strlen(dst);
    while ((*d++ = *src++) != '\0') {}
    return dst;
}

char *strncat(char *dst, const char *src, size_t n) {
    char *d = dst + strlen(dst);
    while (n-- && *src) {
        *d++ = *src++;
    }
    *d = '\0';
    return dst;
}

int strcmp(const char *a, const char *b) {
    while (*a && (*a == *b)) {
        a++;
        b++;
    }
    return (int)(unsigned char)*a - (int)(unsigned char)*b;
}

int strncmp(const char *a, const char *b, size_t n) {
    while (n--) {
        unsigned char ca = (unsigned char)*a++;
        unsigned char cb = (unsigned char)*b++;
        if (ca != cb || ca == 0) {
            return (int)ca - (int)cb;
        }
    }
    return 0;
}

int strcasecmp(const char *a, const char *b) {
    while (*a && (tolower((unsigned char)*a) == tolower((unsigned char)*b))) {
        a++;
        b++;
    }
    return tolower((unsigned char)*a) - tolower((unsigned char)*b);
}

int strncasecmp(const char *a, const char *b, size_t n) {
    while (n--) {
        int ca = tolower((unsigned char)*a++);
        int cb = tolower((unsigned char)*b++);
        if (ca != cb || ca == 0) {
            return ca - cb;
        }
    }
    return 0;
}

char *strchr(const char *s, int c) {
    char ch = (char)c;
    while (*s) {
        if (*s == ch) return (char *)s;
        s++;
    }
    return ch == '\0' ? (char *)s : NULL;
}

char *strrchr(const char *s, int c) {
    char ch = (char)c;
    const char *last = NULL;
    while (*s) {
        if (*s == ch) last = s;
        s++;
    }
    if (ch == '\0') return (char *)s;
    return (char *)last;
}

char *strstr(const char *haystack, const char *needle) {
    if (!*needle) return (char *)haystack;
    size_t nlen = strlen(needle);
    for (const char *p = haystack; *p; p++) {
        if (*p == *needle && strncmp(p, needle, nlen) == 0) {
            return (char *)p;
        }
    }
    return NULL;
}

char *strdup(const char *s) {
    size_t len = strlen(s) + 1;
    char *copy = (char *)malloc(len);
    if (copy) {
        memcpy(copy, s, len);
    }
    return copy;
}

char *strerror(int errnum) {
    (void)errnum;
    return "error";
}

/* ========================================================================= */
/* Heap allocator (free-list with splitting & coalescing, 16-byte aligned)   */
/* ========================================================================= */

typedef struct heap_block {
    size_t size;             /* usable payload bytes (multiple of 16) */
    uint32_t is_free;
    struct heap_block *next;
    uint32_t magic;
} heap_block_t;

#define HEAP_MAGIC 0x48454150u

static heap_block_t *heap_head = NULL;

static void heap_init(void) {
    uintptr_t start = ((uintptr_t)_end + 15u) & ~15u;
    uintptr_t limit = (uintptr_t)HEAP_LIMIT;
    if (limit <= start + sizeof(heap_block_t) + 64u) {
        return;
    }
    heap_head = (heap_block_t *)start;
    heap_head->size = (size_t)(limit - start - sizeof(heap_block_t));
    heap_head->is_free = 1;
    heap_head->next = NULL;
    heap_head->magic = HEAP_MAGIC;
}

void *malloc(size_t size) {
    if (!heap_head) {
        heap_init();
    }
    if (size == 0) {
        size = 16;
    }
    size = (size + 15u) & ~15u;

    heap_block_t *cur = heap_head;
    while (cur) {
        if (cur->is_free && cur->size >= size) {
            if (cur->size >= size + sizeof(heap_block_t) + 32u) {
                heap_block_t *split = (heap_block_t *)((uint8_t *)(cur + 1) + size);
                split->size = cur->size - size - sizeof(heap_block_t);
                split->is_free = 1;
                split->next = cur->next;
                split->magic = HEAP_MAGIC;
                cur->size = size;
                cur->next = split;
            }
            cur->is_free = 0;
            return (void *)(cur + 1);
        }
        cur = cur->next;
    }
    errno = ENOMEM;
    return NULL;
}

void *calloc(size_t nmemb, size_t size) {
    size_t total = nmemb * size;
    if (nmemb != 0 && total / nmemb != size) {
        errno = ENOMEM;
        return NULL;
    }
    void *p = malloc(total);
    if (p) {
        memset(p, 0, total);
    }
    return p;
}

void free(void *ptr) {
    if (!ptr) return;
    heap_block_t *blk = ((heap_block_t *)ptr) - 1;
    if (blk->magic != HEAP_MAGIC) {
        return;
    }
    blk->is_free = 1;
    /* Coalesce consecutive free blocks across the list */
    heap_block_t *cur = heap_head;
    while (cur && cur->next) {
        if (cur->is_free && cur->next->is_free &&
            ((uint8_t *)(cur + 1) + cur->size == (uint8_t *)cur->next)) {
            cur->size += sizeof(heap_block_t) + cur->next->size;
            cur->next = cur->next->next;
        } else {
            cur = cur->next;
        }
    }
}

void *realloc(void *ptr, size_t size) {
    if (!ptr) return malloc(size);
    if (size == 0) {
        free(ptr);
        return NULL;
    }
    heap_block_t *blk = ((heap_block_t *)ptr) - 1;
    if (blk->size >= size) {
        return ptr;
    }
    void *newp = malloc(size);
    if (!newp) return NULL;
    memcpy(newp, ptr, blk->size);
    free(ptr);
    return newp;
}

/* ========================================================================= */
/* Numeric conversion, sorting, process control                              */
/* ========================================================================= */

unsigned long strtoul(const char *nptr, char **endptr, int base) {
    const char *s = nptr;
    while (isspace((unsigned char)*s)) s++;

    int neg = 0;
    if (*s == '-') { neg = 1; s++; }
    else if (*s == '+') { s++; }

    if (base == 0) {
        if (s[0] == '0' && (s[1] == 'x' || s[1] == 'X')) {
            base = 16;
            s += 2;
        } else if (s[0] == '0') {
            base = 8;
            s++;
        } else {
            base = 10;
        }
    } else if (base == 16 && s[0] == '0' && (s[1] == 'x' || s[1] == 'X')) {
        s += 2;
    }

    unsigned long val = 0;
    const char *start = s;
    while (*s) {
        int d;
        if (*s >= '0' && *s <= '9') d = *s - '0';
        else if (*s >= 'a' && *s <= 'z') d = *s - 'a' + 10;
        else if (*s >= 'A' && *s <= 'Z') d = *s - 'A' + 10;
        else break;
        if (d >= base) break;
        val = val * (unsigned long)base + (unsigned long)d;
        s++;
    }

    if (endptr) {
        *endptr = (char *)(s == start ? nptr : s);
    }
    return neg ? (unsigned long)(-(long)val) : val;
}

long strtol(const char *nptr, char **endptr, int base) {
    const char *s = nptr;
    while (isspace((unsigned char)*s)) s++;
    int neg = 0;
    if (*s == '-') { neg = 1; s++; }
    else if (*s == '+') { s++; }
    char *end = NULL;
    unsigned long u = strtoul(s, &end, base);
    if (endptr) {
        *endptr = (end == s) ? (char *)nptr : end;
    }
    return neg ? -(long)u : (long)u;
}

int atoi(const char *s) {
    return (int)strtol(s, NULL, 10);
}

long atol(const char *s) {
    return strtol(s, NULL, 10);
}

double atof(const char *s) {
    (void)s;
    return 0.0;
}

int abs(int x) { return x < 0 ? -x : x; }
long labs(long x) { return x < 0 ? -x : x; }

static void swap_bytes(uint8_t *a, uint8_t *b, size_t size) {
    while (size--) {
        uint8_t t = *a;
        *a++ = *b;
        *b++ = t;
    }
}

/* Heapsort: O(n log n) worst-case, O(1) stack */
void qsort(void *base, size_t nmemb, size_t size,
           int (*compar)(const void *, const void *)) {
    if (nmemb < 2 || size == 0) return;
    uint8_t *arr = (uint8_t *)base;

    for (size_t start = nmemb / 2; start > 0; ) {
        start--;
        size_t root = start;
        while (root * 2 + 1 < nmemb) {
            size_t child = root * 2 + 1;
            if (child + 1 < nmemb &&
                compar(arr + child * size, arr + (child + 1) * size) < 0) {
                child++;
            }
            if (compar(arr + root * size, arr + child * size) < 0) {
                swap_bytes(arr + root * size, arr + child * size, size);
                root = child;
            } else {
                break;
            }
        }
    }

    for (size_t end = nmemb - 1; end > 0; end--) {
        swap_bytes(arr, arr + end * size, size);
        size_t root = 0;
        while (root * 2 + 1 < end) {
            size_t child = root * 2 + 1;
            if (child + 1 < end &&
                compar(arr + child * size, arr + (child + 1) * size) < 0) {
                child++;
            }
            if (compar(arr + root * size, arr + child * size) < 0) {
                swap_bytes(arr + root * size, arr + child * size, size);
                root = child;
            } else {
                break;
            }
        }
    }
}

char *getenv(const char *name) {
    (void)name;
    return NULL;
}

int system(const char *command) {
    (void)command;
    return -1;
}

int atexit(void (*func)(void)) {
    (void)func;
    return 0;
}

void exit(int status) {
    printf("\n[RV32-DOOM] exit(%d)\n", status);
    _halt();
}

void abort(void) {
    uart_puts_raw("\n[RV32-DOOM] abort()\n");
    _halt();
}

void __assert_fail(const char *expr, const char *file, int line) {
    printf("\n[RV32-DOOM] assert failed: %s at %s:%d\n", expr, file, line);
    _halt();
}

static uint32_t rng_state = 1;
void srand(unsigned int seed) { rng_state = seed ? seed : 1; }
int rand(void) {
    rng_state = rng_state * 1103515245u + 12345u;
    return (int)((rng_state >> 16) & 0x7fffu);
}

/* ========================================================================= */
/* Virtual WAD ROM file I/O + UART stdout/stderr                             */
/* ========================================================================= */

struct _FILE {
    int in_use;
    int kind; /* 0 = none, 1 = stdout/stderr, 2 = WAD ROM */
    const uint8_t *base;
    size_t size;
    size_t pos;
    int eof;
    int unget_ch;
};

static struct _FILE _stdin_file  = { 1, 0, NULL, 0, 0, 1, -1 };
static struct _FILE _stdout_file = { 1, 1, NULL, 0, 0, 0, -1 };
static struct _FILE _stderr_file = { 1, 1, NULL, 0, 0, 0, -1 };

FILE *stdin  = &_stdin_file;
FILE *stdout = &_stdout_file;
FILE *stderr = &_stderr_file;

#define MAX_OPEN_FILES 16
static struct _FILE file_pool[MAX_OPEN_FILES];

static int is_wad_path(const char *path) {
    if (!path) return 0;
    const char *base = path;
    for (const char *p = path; *p; p++) {
        if (*p == '/' || *p == '\\') {
            base = p + 1;
        }
    }
    return strcasecmp(base, "freedoom1.wad") == 0 ||
           strcasecmp(base, "freedoom_demo.wad") == 0 ||
           strcasecmp(base, "doom1.wad") == 0 ||
           strcasecmp(base, "doom.wad") == 0;
}

FILE *fopen(const char *path, const char *mode) {
    if (!path || !mode) {
        errno = EINVAL;
        return NULL;
    }
    /* Reject writes/updates cleanly so config/savegames fail gracefully */
    if (mode[0] != 'r' || strchr(mode, '+') != NULL) {
        errno = EACCES;
        return NULL;
    }
    if (!is_wad_path(path)) {
        errno = ENOENT;
        return NULL;
    }
    uint32_t wad_size = MMIO_WAD_SIZE;
    if (wad_size == 0 || wad_size > WAD_ROM_MAX_SIZE) {
        errno = ENOENT;
        return NULL;
    }
    for (int i = 0; i < MAX_OPEN_FILES; i++) {
        if (!file_pool[i].in_use) {
            file_pool[i].in_use = 1;
            file_pool[i].kind = 2;
            file_pool[i].base = (const uint8_t *)WAD_ROM_BASE;
            file_pool[i].size = (size_t)wad_size;
            file_pool[i].pos = 0;
            file_pool[i].eof = 0;
            file_pool[i].unget_ch = -1;
            return &file_pool[i];
        }
    }
    errno = ENOMEM;
    return NULL;
}

int fclose(FILE *fp) {
    if (!fp) return EOF;
    if (fp->kind == 2) {
        fp->in_use = 0;
    }
    return 0;
}

size_t fread(void *ptr, size_t size, size_t nmemb, FILE *fp) {
    if (!fp || fp->kind != 2 || size == 0 || nmemb == 0) {
        return 0;
    }
    size_t avail = (fp->pos < fp->size) ? (fp->size - fp->pos) : 0;
    size_t want = size * nmemb;
    if (want > avail) {
        want = (avail / size) * size;
        fp->eof = 1;
    }
    if (want > 0) {
        memcpy(ptr, fp->base + fp->pos, want);
        fp->pos += want;
    }
    return want / size;
}

size_t fwrite(const void *ptr, size_t size, size_t nmemb, FILE *fp) {
    if (!fp || size == 0 || nmemb == 0) return 0;
    if (fp->kind == 1) {
        const uint8_t *p = (const uint8_t *)ptr;
        size_t total = size * nmemb;
        for (size_t i = 0; i < total; i++) {
            uart_putc(p[i]);
        }
        return nmemb;
    }
    errno = EBADF;
    return 0;
}

int fseek(FILE *fp, long offset, int whence) {
    if (!fp || fp->kind != 2) return -1;
    long target = 0;
    if (whence == SEEK_SET) target = offset;
    else if (whence == SEEK_CUR) target = (long)fp->pos + offset;
    else if (whence == SEEK_END) target = (long)fp->size + offset;
    else return -1;

    if (target < 0) target = 0;
    if ((size_t)target > fp->size) target = (long)fp->size;
    fp->pos = (size_t)target;
    fp->eof = 0;
    fp->unget_ch = -1;
    return 0;
}

long ftell(FILE *fp) {
    if (!fp || fp->kind != 2) return -1;
    return (long)fp->pos;
}

int feof(FILE *fp) {
    if (!fp) return 1;
    return fp->eof || (fp->kind == 2 && fp->pos >= fp->size);
}

int ferror(FILE *fp) {
    (void)fp;
    return 0;
}

int fflush(FILE *fp) {
    (void)fp;
    return 0;
}

int fgetc(FILE *fp) {
    if (!fp || fp->kind != 2) return EOF;
    if (fp->unget_ch >= 0) {
        int c = fp->unget_ch;
        fp->unget_ch = -1;
        return c;
    }
    if (fp->pos >= fp->size) {
        fp->eof = 1;
        return EOF;
    }
    return fp->base[fp->pos++];
}

int getc(FILE *fp) { return fgetc(fp); }

int ungetc(int c, FILE *fp) {
    if (!fp || c == EOF) return EOF;
    fp->unget_ch = (unsigned char)c;
    fp->eof = 0;
    return c;
}

char *fgets(char *s, int size, FILE *fp) {
    if (!s || size <= 0) return NULL;
    int i = 0;
    while (i < size - 1) {
        int c = fgetc(fp);
        if (c == EOF) {
            if (i == 0) return NULL;
            break;
        }
        s[i++] = (char)c;
        if (c == '\n') break;
    }
    s[i] = '\0';
    return s;
}

int fputc(int c, FILE *fp) {
    if (fp && fp->kind == 1) {
        uart_putc(c);
        return (unsigned char)c;
    }
    return EOF;
}

int fputs(const char *s, FILE *fp) {
    if (fp && fp->kind == 1) {
        uart_puts_raw(s);
        return 0;
    }
    return EOF;
}

int putchar(int c) {
    uart_putc(c);
    return (unsigned char)c;
}

int puts(const char *s) {
    uart_puts_raw(s);
    uart_putc('\n');
    return 0;
}

int remove(const char *path) { (void)path; errno = ENOENT; return -1; }
int rename(const char *o, const char *n) { (void)o; (void)n; errno = ENOENT; return -1; }
int fileno(FILE *fp) {
    if (fp == stdin) return 0;
    if (fp == stdout) return 1;
    if (fp == stderr) return 2;
    return -1;
}
void perror(const char *s) {
    if (s && *s) {
        uart_puts_raw(s);
        uart_puts_raw(": ");
    }
    uart_puts_raw("error\n");
}

/* POSIX fd wrappers backed by file_pool (fd = idx + 3) */
int open(const char *pathname, int flags, ...) {
    if ((flags & 3) != O_RDONLY) {
        errno = EACCES;
        return -1;
    }
    FILE *fp = fopen(pathname, "rb");
    if (!fp) return -1;
    return (int)(fp - file_pool) + 3;
}

int close(int fd) {
    if (fd >= 3 && fd < 3 + MAX_OPEN_FILES) {
        return fclose(&file_pool[fd - 3]);
    }
    return 0;
}

ssize_t read(int fd, void *buf, size_t count) {
    if (fd >= 3 && fd < 3 + MAX_OPEN_FILES) {
        return (ssize_t)fread(buf, 1, count, &file_pool[fd - 3]);
    }
    errno = EBADF;
    return -1;
}

ssize_t write(int fd, const void *buf, size_t count) {
    if (fd == 1 || fd == 2) {
        const uint8_t *p = (const uint8_t *)buf;
        for (size_t i = 0; i < count; i++) uart_putc(p[i]);
        return (ssize_t)count;
    }
    errno = EBADF;
    return -1;
}

off_t lseek(int fd, off_t offset, int whence) {
    if (fd >= 3 && fd < 3 + MAX_OPEN_FILES) {
        if (fseek(&file_pool[fd - 3], (long)offset, whence) != 0) return -1;
        return (off_t)ftell(&file_pool[fd - 3]);
    }
    errno = EBADF;
    return -1;
}

int access(const char *pathname, int mode) {
    (void)mode;
    if (is_wad_path(pathname) && MMIO_WAD_SIZE > 0) {
        return 0;
    }
    errno = ENOENT;
    return -1;
}

int stat(const char *pathname, struct stat *st) {
    if (is_wad_path(pathname) && MMIO_WAD_SIZE > 0) {
        if (st) {
            st->st_mode = S_IFREG | 0444;
            st->st_size = (off_t)MMIO_WAD_SIZE;
        }
        return 0;
    }
    errno = ENOENT;
    return -1;
}

int mkdir(const char *pathname, mode_t mode) {
    (void)pathname;
    (void)mode;
    return 0;
}

int isatty(int fd) { (void)fd; return 0; }
int unlink(const char *pathname) { (void)pathname; errno = ENOENT; return -1; }
unsigned int sleep(unsigned int seconds) { (void)seconds; return 0; }
int usleep(unsigned int usec) { (void)usec; return 0; }

time_t time(time_t *tloc) {
    time_t t = (time_t)(MMIO_TIMER_MS / 1000u);
    if (tloc) *tloc = t;
    return t;
}

/* ========================================================================= */
/* Formatted output: vsnprintf / snprintf / sprintf / printf / fprintf       */
/* ========================================================================= */

typedef struct {
    char *buf;
    size_t size;
    size_t pos;
    int to_uart;
} fmt_out_t;

static void fmt_emit(fmt_out_t *out, char c) {
    if (out->to_uart) {
        uart_putc((unsigned char)c);
    } else if (out->buf && out->pos + 1 < out->size) {
        out->buf[out->pos] = c;
    }
    out->pos++;
}

static void fmt_emit_n(fmt_out_t *out, char c, int count) {
    while (count-- > 0) fmt_emit(out, c);
}

static int fmt_core(fmt_out_t *out, const char *fmt, va_list ap) {
    while (*fmt) {
        if (*fmt != '%') {
            fmt_emit(out, *fmt++);
            continue;
        }
        fmt++;
        if (*fmt == '%') {
            fmt_emit(out, '%');
            fmt++;
            continue;
        }

        /* Flags */
        int flag_left = 0, flag_plus = 0, flag_space = 0, flag_zero = 0, flag_alt = 0;
        for (;;) {
            if (*fmt == '-') flag_left = 1;
            else if (*fmt == '+') flag_plus = 1;
            else if (*fmt == ' ') flag_space = 1;
            else if (*fmt == '0') flag_zero = 1;
            else if (*fmt == '#') flag_alt = 1;
            else break;
            fmt++;
        }

        /* Width */
        int width = 0;
        if (*fmt == '*') {
            width = va_arg(ap, int);
            if (width < 0) { flag_left = 1; width = -width; }
            fmt++;
        } else {
            while (isdigit((unsigned char)*fmt)) {
                width = width * 10 + (*fmt++ - '0');
            }
        }

        /* Precision */
        int prec = -1;
        if (*fmt == '.') {
            fmt++;
            prec = 0;
            if (*fmt == '*') {
                prec = va_arg(ap, int);
                if (prec < 0) prec = -1;
                fmt++;
            } else {
                while (isdigit((unsigned char)*fmt)) {
                    prec = prec * 10 + (*fmt++ - '0');
                }
            }
        }

        /* Length modifiers */
        int is_long = 0;
        if (*fmt == 'l') {
            fmt++;
            is_long = 1;
            if (*fmt == 'l') { fmt++; is_long = 2; }
        } else if (*fmt == 'h') {
            fmt++;
            if (*fmt == 'h') fmt++;
        } else if (*fmt == 'z') {
            fmt++;
            is_long = 1;
        }

        char spec = *fmt ? *fmt++ : '\0';

        if (spec == 'c') {
            char ch = (char)va_arg(ap, int);
            int pad = width > 1 ? width - 1 : 0;
            if (!flag_left) fmt_emit_n(out, ' ', pad);
            fmt_emit(out, ch);
            if (flag_left) fmt_emit_n(out, ' ', pad);
        } else if (spec == 's') {
            const char *s = va_arg(ap, const char *);
            if (!s) s = "(null)";
            size_t len = (prec >= 0) ? strnlen(s, (size_t)prec) : strlen(s);
            int pad = (width > (int)len) ? (width - (int)len) : 0;
            if (!flag_left) fmt_emit_n(out, ' ', pad);
            for (size_t i = 0; i < len; i++) fmt_emit(out, s[i]);
            if (flag_left) fmt_emit_n(out, ' ', pad);
        } else if (spec == 'd' || spec == 'i' || spec == 'u' ||
                   spec == 'x' || spec == 'X' || spec == 'o' || spec == 'p') {
            uint64_t uval = 0;
            int neg = 0;
            unsigned int base = 10;
            int upper = 0;

            if (spec == 'p') {
                uval = (uintptr_t)va_arg(ap, void *);
                base = 16;
                flag_alt = 1;
            } else if (spec == 'd' || spec == 'i') {
                int64_t sval = (is_long == 2) ? va_arg(ap, long long) :
                               (is_long == 1) ? va_arg(ap, long) :
                                                va_arg(ap, int);
                if (sval < 0) {
                    neg = 1;
                    uval = (uint64_t)(-(sval + 1)) + 1u;
                } else {
                    uval = (uint64_t)sval;
                }
            } else {
                uval = (is_long == 2) ? va_arg(ap, unsigned long long) :
                       (is_long == 1) ? va_arg(ap, unsigned long) :
                                        va_arg(ap, unsigned int);
                if (spec == 'x') base = 16;
                else if (spec == 'X') { base = 16; upper = 1; }
                else if (spec == 'o') base = 8;
            }

            char tmp[32];
            int n = 0;
            const char *digits = upper ? "0123456789ABCDEF" : "0123456789abcdef";
            if (uval == 0) {
                if (prec != 0) tmp[n++] = '0';
            } else {
                while (uval > 0) {
                    tmp[n++] = digits[uval % base];
                    uval /= base;
                }
            }

            char prefix[4];
            int plen = 0;
            if (neg) prefix[plen++] = '-';
            else if (flag_plus && (spec == 'd' || spec == 'i')) prefix[plen++] = '+';
            else if (flag_space && (spec == 'd' || spec == 'i')) prefix[plen++] = ' ';

            if (flag_alt && base == 16 && (spec == 'p' || n > 0)) {
                prefix[plen++] = '0';
                prefix[plen++] = upper ? 'X' : 'x';
            }

            int zeroes = (prec > n) ? (prec - n) : 0;
            int total = plen + zeroes + n;
            int pad = (width > total) ? (width - total) : 0;

            if (!flag_left && (!flag_zero || prec >= 0)) {
                fmt_emit_n(out, ' ', pad);
            }
            for (int i = 0; i < plen; i++) fmt_emit(out, prefix[i]);
            if (!flag_left && flag_zero && prec < 0) {
                fmt_emit_n(out, '0', pad);
            }
            fmt_emit_n(out, '0', zeroes);
            for (int i = n - 1; i >= 0; i--) fmt_emit(out, tmp[i]);
            if (flag_left) {
                fmt_emit_n(out, ' ', pad);
            }
        } else if (spec != '\0') {
            fmt_emit(out, spec);
        }
    }

    if (!out->to_uart && out->buf && out->size > 0) {
        size_t term = (out->pos < out->size) ? out->pos : (out->size - 1);
        out->buf[term] = '\0';
    }
    return (int)out->pos;
}

int vsnprintf(char *buf, size_t size, const char *fmt, va_list ap) {
    fmt_out_t out = { buf, size, 0, 0 };
    return fmt_core(&out, fmt, ap);
}

int vsprintf(char *buf, const char *fmt, va_list ap) {
    return vsnprintf(buf, (size_t)INT_MAX, fmt, ap);
}

int snprintf(char *buf, size_t size, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsnprintf(buf, size, fmt, ap);
    va_end(ap);
    return r;
}

int sprintf(char *buf, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vsprintf(buf, fmt, ap);
    va_end(ap);
    return r;
}

int vprintf(const char *fmt, va_list ap) {
    fmt_out_t out = { NULL, 0, 0, 1 };
    return fmt_core(&out, fmt, ap);
}

int vfprintf(FILE *fp, const char *fmt, va_list ap) {
    if (!fp || fp->kind != 1) return 0;
    return vprintf(fmt, ap);
}

int printf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vprintf(fmt, ap);
    va_end(ap);
    return r;
}

int fprintf(FILE *fp, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int r = vfprintf(fp, fmt, ap);
    va_end(ap);
    return r;
}

/* ========================================================================= */
/* Minimal sscanf / fscanf (used by Doom config & integer parsing)           */
/* ========================================================================= */

int sscanf(const char *str, const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    int assigned = 0;
    const char *s = str;
    const char *f = fmt;

    while (*f) {
        if (isspace((unsigned char)*f)) {
            while (isspace((unsigned char)*f)) f++;
            while (isspace((unsigned char)*s)) s++;
            continue;
        }
        if (*f != '%') {
            if (*s != *f) break;
            s++;
            f++;
            continue;
        }
        f++;
        if (*f == '%') {
            if (*s != '%') break;
            s++;
            f++;
            continue;
        }

        int suppress = 0;
        if (*f == '*') { suppress = 1; f++; }

        int width = 0;
        while (isdigit((unsigned char)*f)) {
            width = width * 10 + (*f++ - '0');
        }
        if (*f == 'l' || *f == 'h') f++;

        char spec = *f++;
        if (spec == 'd' || spec == 'i' || spec == 'u' || spec == 'x' || spec == 'X' || spec == 'o') {
            while (isspace((unsigned char)*s)) s++;
            if (!*s) break;
            int base = 10;
            if (spec == 'i') base = 0;
            else if (spec == 'x' || spec == 'X') base = 16;
            else if (spec == 'o') base = 8;

            char tmp[64];
            int len = 0;
            int lim = (width > 0 && width < 63) ? width : 63;
            const char *p = s;
            if ((*p == '+' || *p == '-') && len < lim) tmp[len++] = *p++;
            if ((base == 0 || base == 16) && p[0] == '0' && (p[1] == 'x' || p[1] == 'X') && len + 2 <= lim) {
                tmp[len++] = *p++;
                tmp[len++] = *p++;
            }
            while (*p && len < lim) {
                char c = *p;
                int ok = isdigit((unsigned char)c) ||
                         ((base == 16 || base == 0) && isxdigit((unsigned char)c));
                if (!ok) break;
                tmp[len++] = *p++;
            }
            tmp[len] = '\0';
            char *end = NULL;
            long val = (spec == 'u' || spec == 'x' || spec == 'X' || spec == 'o')
                           ? (long)strtoul(tmp, &end, base)
                           : strtol(tmp, &end, base);
            if (end == tmp) break;
            s += (end - tmp);
            if (!suppress) {
                if (spec == 'u' || spec == 'x' || spec == 'X' || spec == 'o') {
                    *va_arg(ap, unsigned int *) = (unsigned int)val;
                } else {
                    *va_arg(ap, int *) = (int)val;
                }
                assigned++;
            }
        } else if (spec == 's') {
            while (isspace((unsigned char)*s)) s++;
            if (!*s) break;
            char *dst = suppress ? NULL : va_arg(ap, char *);
            int count = 0;
            while (*s && !isspace((unsigned char)*s) && (width == 0 || count < width)) {
                if (dst) dst[count] = *s;
                s++;
                count++;
            }
            if (dst) dst[count] = '\0';
            if (!suppress) assigned++;
        } else if (spec == 'c') {
            if (!*s) break;
            int n = width > 0 ? width : 1;
            char *dst = suppress ? NULL : va_arg(ap, char *);
            for (int i = 0; i < n && *s; i++) {
                if (dst) dst[i] = *s;
                s++;
            }
            if (!suppress) assigned++;
        } else {
            break;
        }
    }

    va_end(ap);
    return assigned;
}

int fscanf(FILE *fp, const char *fmt, ...) {
    (void)fp;
    (void)fmt;
    return EOF;
}

/* ========================================================================= */
/* Minimal math & soft-float helpers (Doom core is 100% fixed-point; these   */
/* only satisfy rare UI/timedemo helpers like G_CheckDemoStatus)             */
/* ========================================================================= */

static inline uint32_t f32_to_u32(float f) {
    union { float f; uint32_t u; } v = { f };
    return v.u;
}

static inline float u32_to_f32(uint32_t u) {
    union { uint32_t u; float f; } v = { u };
    return v.f;
}

static inline uint64_t f64_to_u64(double d) {
    union { double d; uint64_t u; } v = { d };
    return v.u;
}

static inline double u64_to_f64(uint64_t u) {
    union { uint64_t u; double d; } v = { u };
    return v.d;
}

double fabs(double x) {
    return u64_to_f64(f64_to_u64(x) & 0x7FFFFFFFFFFFFFFFULL);
}

float fabsf(float x) {
    return u32_to_f32(f32_to_u32(x) & 0x7FFFFFFFu);
}

double floor(double x) { return x; }
double ceil(double x)  { return x; }
double sqrt(double x)  { (void)x; return 0.0; }
double sin(double x)   { (void)x; return 0.0; }
double cos(double x)   { (void)x; return 1.0; }
double pow(double x, double y) { (void)x; (void)y; return 1.0; }

float __floatsisf(int32_t a) {
    if (a == 0) return u32_to_f32(0);
    uint32_t sign = 0;
    uint32_t mag;
    if (a < 0) {
        sign = 0x80000000u;
        mag = (uint32_t)(-(a + 1)) + 1u;
    } else {
        mag = (uint32_t)a;
    }
    int msb = 31;
    while (msb > 0 && ((mag >> msb) & 1u) == 0u) msb--;
    uint32_t exp = (uint32_t)(msb + 127);
    uint32_t frac = (msb >= 23) ? ((mag >> (msb - 23)) & 0x7FFFFFu)
                                : ((mag << (23 - msb)) & 0x7FFFFFu);
    return u32_to_f32(sign | (exp << 23) | frac);
}

int32_t __fixsfsi(float fa) {
    uint32_t a = f32_to_u32(fa);
    uint32_t sign = a >> 31;
    int exp = (int)((a >> 23) & 0xFFu) - 127;
    if (exp < 0) return 0;
    if (exp >= 31) return sign ? INT32_MIN : INT32_MAX;
    uint32_t sig = (a & 0x7FFFFFu) | 0x800000u;
    uint32_t val = (exp >= 23) ? (sig << (exp - 23)) : (sig >> (23 - exp));
    return sign ? -(int32_t)val : (int32_t)val;
}

double __extendsfdf2(float fa) {
    uint32_t a = f32_to_u32(fa);
    uint64_t sign = (uint64_t)(a >> 31) << 63;
    uint32_t exp = (a >> 23) & 0xFFu;
    uint32_t frac = a & 0x7FFFFFu;
    if (exp == 0) return u64_to_f64(sign);
    if (exp == 0xFFu) return u64_to_f64(sign | (0x7FFULL << 52) | ((uint64_t)frac << 29));
    uint64_t dexp = (uint64_t)(exp - 127 + 1023);
    return u64_to_f64(sign | (dexp << 52) | ((uint64_t)frac << 29));
}

float __mulsf3(float fa, float fb) {
    uint32_t a = f32_to_u32(fa), b = f32_to_u32(fb);
    uint32_t sign = (a ^ b) & 0x80000000u;
    int ea = (int)((a >> 23) & 0xFFu);
    int eb = (int)((b >> 23) & 0xFFu);
    if (ea == 0 || eb == 0) return u32_to_f32(sign);
    uint64_t sa = (a & 0x7FFFFFu) | 0x800000u;
    uint64_t sb = (b & 0x7FFFFFu) | 0x800000u;
    uint64_t prod = sa * sb;
    int exp = ea + eb - 127;
    if (prod & (1ULL << 47)) {
        prod >>= 24;
        exp++;
    } else {
        prod >>= 23;
    }
    if (exp <= 0) return u32_to_f32(sign);
    if (exp >= 255) return u32_to_f32(sign | 0x7F800000u);
    return u32_to_f32(sign | ((uint32_t)exp << 23) | ((uint32_t)prod & 0x7FFFFFu));
}

float __divsf3(float fa, float fb) {
    uint32_t a = f32_to_u32(fa), b = f32_to_u32(fb);
    uint32_t sign = (a ^ b) & 0x80000000u;
    int ea = (int)((a >> 23) & 0xFFu);
    int eb = (int)((b >> 23) & 0xFFu);
    if (ea == 0) return u32_to_f32(sign);
    if (eb == 0) return u32_to_f32(sign | 0x7F800000u);
    uint64_t sa = (uint64_t)((a & 0x7FFFFFu) | 0x800000u) << 24;
    uint64_t sb = (uint64_t)((b & 0x7FFFFFu) | 0x800000u);
    uint64_t q = sa / sb;
    int exp = ea - eb + 127;
    if ((q & (1ULL << 24)) == 0) {
        q <<= 1;
        exp--;
    }
    q >>= 1;
    if (exp <= 0) return u32_to_f32(sign);
    if (exp >= 255) return u32_to_f32(sign | 0x7F800000u);
    return u32_to_f32(sign | ((uint32_t)exp << 23) | ((uint32_t)q & 0x7FFFFFu));
}

float __addsf3(float fa, float fb) {
    uint32_t a = f32_to_u32(fa), b = f32_to_u32(fb);
    int ea = (int)((a >> 23) & 0xFFu);
    int eb = (int)((b >> 23) & 0xFFu);
    if (ea == 0) return fb;
    if (eb == 0) return fa;
    if (ea < eb || (ea == eb && (a & 0x7FFFFFu) < (b & 0x7FFFFFu))) {
        uint32_t t = a; a = b; b = t;
        int te = ea; ea = eb; eb = te;
    }
    uint32_t sign = a & 0x80000000u;
    uint32_t sa = (a & 0x7FFFFFu) | 0x800000u;
    uint32_t sb = (b & 0x7FFFFFu) | 0x800000u;
    int diff = ea - eb;
    sb = (diff >= 32) ? 0u : (sb >> diff);
    uint32_t s;
    if ((a ^ b) & 0x80000000u) {
        if (sa == sb) return u32_to_f32(0);
        s = sa - sb;
        while ((s & 0x800000u) == 0 && ea > 0) { s <<= 1; ea--; }
    } else {
        s = sa + sb;
        if (s & 0x1000000u) { s >>= 1; ea++; }
    }
    if (ea <= 0) return u32_to_f32(0);
    if (ea >= 255) return u32_to_f32(sign | 0x7F800000u);
    return u32_to_f32(sign | ((uint32_t)ea << 23) | (s & 0x7FFFFFu));
}

int __ltdf2(double da, double db) {
    uint64_t a = f64_to_u64(da), b = f64_to_u64(db);
    if (((a | b) << 1) == 0) return 0; /* +0 == -0 */
    int64_t sa = (a & (1ULL << 63)) ? -(int64_t)(a & 0x7FFFFFFFFFFFFFFFULL) : (int64_t)a;
    int64_t sb = (b & (1ULL << 63)) ? -(int64_t)(b & 0x7FFFFFFFFFFFFFFFULL) : (int64_t)b;
    if (sa < sb) return -1;
    if (sa > sb) return 1;
    return 0;
}

/* ========================================================================= */
/* 64-bit integer compiler-rt helpers for RV32IM                             */
/* ========================================================================= */

/* Fast hardware-divu-assisted 64-bit unsigned division for RV32IM.
 * Uses 1-instruction 32/32 divu when possible and Knuth 2-step base-2^16
 * division when d <= 0xFFFFFFFF (covering 100% of Doom FixedDiv calls). */
static inline int clz32(uint32_t x) {
    int n = 0;
    if ((x & 0xFFFF0000u) == 0) { n += 16; x <<= 16; }
    if ((x & 0xFF000000u) == 0) { n += 8;  x <<= 8;  }
    if ((x & 0xF0000000u) == 0) { n += 4;  x <<= 4;  }
    if ((x & 0xC0000000u) == 0) { n += 2;  x <<= 2;  }
    if ((x & 0x80000000u) == 0) { n += 1; }
    return n;
}

static uint32_t udiv64_by_32(uint32_t hi, uint32_t lo, uint32_t d, uint32_t *rem_out) {
    /* Precondition: hi < d (quotient fits in 32 bits) */
    int s = clz32(d);
    if (s > 0) {
        d <<= s;
        hi = (hi << s) | (lo >> (32 - s));
        lo <<= s;
    }
    uint32_t vn1 = d >> 16;
    uint32_t vn0 = d & 0xFFFFu;
    uint32_t un1 = lo >> 16;
    uint32_t un0 = lo & 0xFFFFu;

    /* High 16-bit quotient digit */
    uint32_t q1 = hi / vn1;
    uint32_t rhat = hi - q1 * vn1;
    while (q1 >= 0x10000u || q1 * vn0 > ((rhat << 16) | un1)) {
        q1--;
        rhat += vn1;
        if (rhat >= 0x10000u) break;
    }
    uint32_t un21 = (hi << 16) + un1 - q1 * d;

    /* Low 16-bit quotient digit */
    uint32_t q0 = un21 / vn1;
    rhat = un21 - q0 * vn1;
    while (q0 >= 0x10000u || q0 * vn0 > ((rhat << 16) | un0)) {
        q0--;
        rhat += vn1;
        if (rhat >= 0x10000u) break;
    }
    if (rem_out) {
        *rem_out = ((un21 << 16) + un0 - q0 * d) >> s;
    }
    return (q1 << 16) | q0;
}

uint64_t __udivmoddi4(uint64_t n, uint64_t d, uint64_t *rem) {
    if (d == 0) {
        if (rem) *rem = 0;
        return 0;
    }
    uint32_t dhi = (uint32_t)(d >> 32);
    uint32_t dlo = (uint32_t)d;
    uint32_t nhi = (uint32_t)(n >> 32);
    uint32_t nlo = (uint32_t)n;

    if (dhi == 0) {
        if (nhi == 0) {
            uint32_t q = nlo / dlo;
            if (rem) *rem = nlo - q * dlo;
            return (uint64_t)q;
        }
        uint32_t qhi = 0;
        if (nhi >= dlo) {
            qhi = nhi / dlo;
            nhi -= qhi * dlo;
        }
        uint32_t r32 = 0;
        uint32_t qlo = udiv64_by_32(nhi, nlo, dlo, rem ? &r32 : NULL);
        if (rem) *rem = (uint64_t)r32;
        return ((uint64_t)qhi << 32) | (uint64_t)qlo;
    }

    if (nhi < dhi) {
        if (rem) *rem = n;
        return 0;
    }

    /* Full 64-bit divisor fallback */
    uint64_t q = 0, r = 0;
    for (int i = 63; i >= 0; i--) {
        r = (r << 1) | ((n >> i) & 1ULL);
        if (r >= d) {
            r -= d;
            q |= (1ULL << i);
        }
    }
    if (rem) *rem = r;
    return q;
}

uint64_t __udivdi3(uint64_t n, uint64_t d) {
    return __udivmoddi4(n, d, NULL);
}

uint64_t __umoddi3(uint64_t n, uint64_t d) {
    uint64_t r = 0;
    __udivmoddi4(n, d, &r);
    return r;
}

int64_t __divdi3(int64_t n, int64_t d) {
    int neg = (n < 0) ^ (d < 0);
    uint64_t un = (n < 0) ? (uint64_t)(-(n + 1)) + 1ULL : (uint64_t)n;
    uint64_t ud = (d < 0) ? (uint64_t)(-(d + 1)) + 1ULL : (uint64_t)d;
    uint64_t q = __udivmoddi4(un, ud, NULL);
    return neg ? -(int64_t)q : (int64_t)q;
}

int64_t __moddi3(int64_t n, int64_t d) {
    int neg = (n < 0);
    uint64_t un = (n < 0) ? (uint64_t)(-(n + 1)) + 1ULL : (uint64_t)n;
    uint64_t ud = (d < 0) ? (uint64_t)(-(d + 1)) + 1ULL : (uint64_t)d;
    uint64_t r = 0;
    __udivmoddi4(un, ud, &r);
    return neg ? -(int64_t)r : (int64_t)r;
}

uint64_t __ashldi3(uint64_t a, int b) {
    if (b == 0) return a;
    uint32_t lo = (uint32_t)a;
    uint32_t hi = (uint32_t)(a >> 32);
    if (b >= 32) {
        hi = lo << (b - 32);
        lo = 0;
    } else {
        hi = (hi << b) | (lo >> (32 - b));
        lo = lo << b;
    }
    return ((uint64_t)hi << 32) | lo;
}

uint64_t __lshrdi3(uint64_t a, int b) {
    if (b == 0) return a;
    uint32_t lo = (uint32_t)a;
    uint32_t hi = (uint32_t)(a >> 32);
    if (b >= 32) {
        lo = hi >> (b - 32);
        hi = 0;
    } else {
        lo = (lo >> b) | (hi << (32 - b));
        hi = hi >> b;
    }
    return ((uint64_t)hi << 32) | lo;
}

int64_t __ashrdi3(int64_t a, int b) {
    if (b == 0) return a;
    uint32_t lo = (uint32_t)(uint64_t)a;
    int32_t hi = (int32_t)((uint64_t)a >> 32);
    if (b >= 32) {
        lo = (uint32_t)(hi >> (b - 32));
        hi = hi >> 31;
    } else {
        lo = (lo >> b) | ((uint32_t)hi << (32 - b));
        hi = hi >> b;
    }
    return (int64_t)(((uint64_t)(uint32_t)hi << 32) | lo);
}

uint64_t __muldi3(uint64_t a, uint64_t b) {
    uint32_t a0 = (uint32_t)a;
    uint32_t a1 = (uint32_t)(a >> 32);
    uint32_t b0 = (uint32_t)b;
    uint32_t b1 = (uint32_t)(b >> 32);
    /* Compute a0*b0 using 16-bit halves to avoid recursion into __muldi3 */
    uint32_t a0l = a0 & 0xFFFFu, a0h = a0 >> 16;
    uint32_t b0l = b0 & 0xFFFFu, b0h = b0 >> 16;
    uint32_t p0 = a0l * b0l;
    uint32_t p1 = a0l * b0h;
    uint32_t p2 = a0h * b0l;
    uint32_t p3 = a0h * b0h;
    uint32_t mid = (p0 >> 16) + (p1 & 0xFFFFu) + (p2 & 0xFFFFu);
    uint32_t lo = (p0 & 0xFFFFu) | (mid << 16);
    uint32_t hi = p3 + (p1 >> 16) + (p2 >> 16) + (mid >> 16) + a0 * b1 + a1 * b0;
    return ((uint64_t)hi << 32) | lo;
}
