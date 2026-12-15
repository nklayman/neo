#ifndef _STDIO_H
#define _STDIO_H

#include <stddef.h>
#include <stdarg.h>

#define EOF       (-1)
#define SEEK_SET  0
#define SEEK_CUR  1
#define SEEK_END  2
#define BUFSIZ    1024
#define FILENAME_MAX 256

typedef struct _FILE FILE;

extern FILE *stdin;
extern FILE *stdout;
extern FILE *stderr;

FILE  *fopen(const char *path, const char *mode);
int    fclose(FILE *fp);
size_t fread(void *ptr, size_t size, size_t nmemb, FILE *fp);
size_t fwrite(const void *ptr, size_t size, size_t nmemb, FILE *fp);
int    fseek(FILE *fp, long offset, int whence);
long   ftell(FILE *fp);
int    feof(FILE *fp);
int    ferror(FILE *fp);
int    fflush(FILE *fp);
int    fgetc(FILE *fp);
int    fputc(int c, FILE *fp);
char  *fgets(char *s, int size, FILE *fp);
int    fputs(const char *s, FILE *fp);
int    getc(FILE *fp);
int    ungetc(int c, FILE *fp);
int    remove(const char *path);
int    rename(const char *oldpath, const char *newpath);

int    putchar(int c);
int    puts(const char *s);
int    printf(const char *fmt, ...);
int    fprintf(FILE *fp, const char *fmt, ...);
int    sprintf(char *buf, const char *fmt, ...);
int    snprintf(char *buf, size_t size, const char *fmt, ...);
int    vprintf(const char *fmt, va_list ap);
int    vfprintf(FILE *fp, const char *fmt, va_list ap);
int    vsprintf(char *buf, const char *fmt, va_list ap);
int    vsnprintf(char *buf, size_t size, const char *fmt, va_list ap);
int    sscanf(const char *str, const char *fmt, ...);
int    fscanf(FILE *fp, const char *fmt, ...);
int    fileno(FILE *fp);
void   perror(const char *s);

#endif
