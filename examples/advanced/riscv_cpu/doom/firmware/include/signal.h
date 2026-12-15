#ifndef _SIGNAL_H
#define _SIGNAL_H

typedef void (*sighandler_t)(int);
#define SIG_DFL ((sighandler_t)0)
#define SIG_IGN ((sighandler_t)1)
#define SIGINT  2
#define SIGTERM 15
#define SIGSEGV 11

static inline sighandler_t signal(int sig, sighandler_t handler) {
    (void)sig;
    return handler;
}

#endif
