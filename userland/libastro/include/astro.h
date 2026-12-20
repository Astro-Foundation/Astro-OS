#ifndef ASTRO_H
#define ASTRO_H
#include <stddef.h>
#include <stdint.h>
#include <sys/types.h>
long astro_syscall3(long n, long a, long b, long c);
long astro_syscall4(long n, long a, long b, long c, long d);
ssize_t astro_write(int fd, const void *buf, size_t len);
ssize_t astro_read(int fd, void *buf, size_t len);
int astro_open(const char *path, int flags);
int astro_close(int fd);
int astro_chdir(const char *path);
char *astro_getcwd(char *buf, size_t size);
int astro_mkdir(const char *path, unsigned mode);
int astro_access(const char *path, int mode);
#endif
