#ifndef _UNISTD_H
#define _UNISTD_H

#include <stddef.h>
#include <sys/types.h>

#define F_OK 0
#define R_OK 4
#define W_OK 2
#define X_OK 1

int     access(const char *pathname, int mode);
int     close(int fd);
ssize_t read(int fd, void *buf, size_t count);
ssize_t write(int fd, const void *buf, size_t count);
off_t   lseek(int fd, off_t offset, int whence);
int     isatty(int fd);
int     unlink(const char *pathname);
unsigned int sleep(unsigned int seconds);
int     usleep(unsigned int usec);

#endif
