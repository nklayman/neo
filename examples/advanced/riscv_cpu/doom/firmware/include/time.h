#ifndef _TIME_H
#define _TIME_H

#include <sys/types.h>

struct timeval {
    time_t tv_sec;
    int32_t tv_usec;
};

time_t time(time_t *tloc);

#endif
