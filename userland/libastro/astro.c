#include "astro.h"

long astro_syscall3(long n, long a, long b, long c) {
    long result;
    __asm__ volatile("syscall" : "=a"(result) : "a"(n), "D"(a), "S"(b), "d"(c) : "rcx", "r11", "memory");
    return result;
}
long astro_syscall4(long n, long a, long b, long c, long d) {
    long result;
    register long r10 __asm__("r10") = d;
    __asm__ volatile("syscall" : "=a"(result) : "a"(n), "D"(a), "S"(b), "d"(c), "r"(r10) : "rcx", "r11", "memory");
    return result;
}
ssize_t astro_write(int fd, const void *p, size_t n) { return astro_syscall3(1, fd, (long)p, n); }
ssize_t astro_read(int fd, void *p, size_t n) { return astro_syscall3(0, fd, (long)p, n); }
int astro_open(const char *p, int flags) { return (int)astro_syscall3(2,(long)p,flags,0644); }
int astro_close(int fd) { return (int)astro_syscall3(3,fd,0,0); }
int astro_chdir(const char *p) { return (int)astro_syscall3(80,(long)p,0,0); }
char *astro_getcwd(char *b,size_t n) { long r=astro_syscall3(79,(long)b,n,0); return r<0 ? (char *)0 : b; }
int astro_mkdir(const char *p,unsigned m) { return (int)astro_syscall3(83,(long)p,m,0); }
int astro_access(const char *p,int m) { return (int)astro_syscall3(21,(long)p,m,0); }
