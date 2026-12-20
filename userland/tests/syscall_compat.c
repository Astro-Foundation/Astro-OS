#include "astro.h"

int main(void);

__attribute__((naked, noreturn)) void _start(void) {
    __asm__("call main\n"
            "mov %rax, %rdi\n"
            "mov $60, %rax\n"
            "syscall\n"
            "ud2\n");
}

static size_t string_len(const char *s) { size_t n=0; while(s[n]) ++n; return n; }
static long syscall5(long n,long a,long b,long c,long d,long e) {
    register long r10 __asm__("r10")=d; register long r8 __asm__("r8")=e;
    long result; __asm__ volatile("syscall":"=a"(result):"a"(n),"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8):"rcx","r11","memory"); return result;
}
static long syscall6(long n,long a,long b,long c,long d,long e,long f) {
    register long r10 __asm__("r10")=d; register long r8 __asm__("r8")=e; register long r9 __asm__("r9")=f;
    long result; __asm__ volatile("syscall":"=a"(result):"a"(n),"D"(a),"S"(b),"d"(c),"r"(r10),"r"(r8),"r"(r9):"rcx","r11","memory"); return result;
}
static int fail(const char *s) { astro_write(2, "FAIL: ", 6); astro_write(2,s, string_len(s)); astro_write(2,"\n",1); return 1; }
int main(void) {
    const char msg[]="AstroOS syscall ABI test\n";
    if (astro_write(1,msg,sizeof(msg)-1)!=(ssize_t)(sizeof(msg)-1)) return fail("write");
    char cwd[256]; if (!astro_getcwd(cwd,sizeof cwd)) return fail("getcwd");
    unsigned char ts[16]; if (astro_syscall3(228,1,(long)ts,0)<0) return fail("clock_gettime");
    unsigned long long st[18]; /* Linux struct stat, 144 bytes */
    if (astro_syscall3(4,(long)"/",(long)st,0)<0) return fail("stat root");
    if (((unsigned)st[3] & 0170000) != 0040000) return fail("stat root is a directory");
    unsigned char sx[256];
    if (syscall5(332,-100,(long)"/",0,0x7ff,(long)sx)!=0 || *(unsigned short *)(sx+28)!=0040755) return fail("statx root mode");
    unsigned long long ca[8]={0}; ca[0]=17; /* SIGCHLD, fork-like clone3 */
    long child=syscall5(435,(long)ca,64,0,0,0);
    if(child<0) return fail("clone3");
    if(child==0) { astro_syscall3(60,0,0,0); for(;;) {} }
    long status=0;
    if(astro_syscall4(61,child,(long)&status,0,0)!=child || status!=0) return fail("clone3 child wait");
    unsigned long long robust[3]={0,0,0}, robust_head=0, robust_len=0;
    robust[0]=(unsigned long long)robust;
    if(astro_syscall3(273,(long)robust,24,0)!=0 || astro_syscall3(274,0,(long)&robust_head,(long)&robust_len)!=0 || robust_head!=(unsigned long long)robust || robust_len!=24) return fail("robust futex list registration");
    if (astro_access("/",0)) return fail("access root");
    if (astro_mkdir("/tmp/abi-test",0700) && astro_access("/tmp/abi-test",0)) return fail("mkdir/access");
    int fd=astro_open("/tmp/abi-test/data",0x41); if(fd<0) return fail("open create");
    if(astro_write(fd,"abc",3)!=3) return fail("file write"); astro_close(fd);
    fd=astro_open("/tmp/abi-test/data",0); if(fd<0) return fail("reopen");
    if (astro_syscall3(5,fd,(long)st,0)<0 || st[6]!=3 || ((unsigned)st[3] & 0170000)!=0100000) return fail("fstat file size/mode");
    if(astro_syscall3(72,fd,1,0)!=0) return fail("fcntl F_GETFD");
    if(astro_syscall3(72,fd,2,1)!=0) return fail("fcntl F_SETFD");
    if(astro_syscall3(72,fd,3,0)!=0) return fail("fcntl F_GETFL");
    if(astro_syscall3(72,fd,4,0x400)!=0 || astro_syscall3(72,fd,3,0)!=0x400) return fail("fcntl append flags");
    int copy=(int)astro_syscall3(32,fd,0,0); if(copy<0) return fail("dup");
    char ch; if(astro_read(fd,&ch,1)!=1 || ch!='a') return fail("read");
    if(astro_read(copy,&ch,1)!=1 || ch!='b') return fail("shared dup offset");
    astro_close(copy); astro_close(fd);
    int p[2]; if(astro_syscall3(293,(long)p,0,0)) return fail("pipe2");
    if(astro_syscall3(33,p[1],1,0)!=1) return fail("dup2");
    if(astro_write(1,"x",1)!=1 || astro_read(p[0],&ch,1)!=1 || ch!='x') return fail("pipe/dup2");
    int pair[2]; if(astro_syscall4(53,1,1,0,(long)pair)) return fail("socketpair for SCM_RIGHTS");
    struct { unsigned long long base,len; } siov={ (unsigned long long)"d",1 }, riov={ (unsigned long long)&ch,1 };
    unsigned char control[24]={0}; *(unsigned long long*)control=20; *(int*)(control+8)=1; *(int*)(control+12)=1; *(int*)(control+16)=p[0];
    struct { unsigned long long name; unsigned namelen; unsigned pad; unsigned long long iov; unsigned long long iovlen; unsigned long long control; unsigned long long controllen; unsigned flags; unsigned pad2; } sm={0,0,0,(unsigned long long)&siov,1,(unsigned long long)control,24,0,0}, rm={0,0,0,(unsigned long long)&riov,1,(unsigned long long)control,24,0,0};
    if(astro_syscall3(46,pair[0],(long)&sm,0)!=1 || astro_syscall3(47,pair[1],(long)&rm,0)!=1) return fail("SCM_RIGHTS send/recv");
    int received_fd=*(int*)(control+16); if(received_fd<0 || astro_write(p[1],"z",1)!=1 || astro_read(received_fd,&ch,1)!=1 || ch!='z') return fail("SCM_RIGHTS transferred descriptor");
    astro_close(received_fd); astro_close(pair[0]); astro_close(pair[1]);
    if(astro_syscall3(61,(long)-1,0,1)!=-10) return fail("wait4");
    if(astro_syscall3(88,(long)"data",(long)"/tmp/abi-test/link",0)) return fail("symlink");
    char target[16]; if(astro_syscall3(89,(long)"/tmp/abi-test/link",(long)target,sizeof target)!=4 || target[0]!='d') return fail("readlink");
    /* ---- small compat batch ---- */
    if (astro_syscall3(102,0,0,0)!=0 || astro_syscall3(104,0,0,0)!=0) return fail("getuid/getgid");
    if (astro_syscall3(186,0,0,0)!=astro_syscall3(39,0,0,0)) return fail("gettid");
    long old_mask=astro_syscall3(95,077,0,0); if (astro_syscall3(95,old_mask,0,0)!=077) return fail("umask");
    unsigned long long si[14]; if (astro_syscall3(99,(long)si,0,0)!=0 || si[4]==0) return fail("sysinfo");
    unsigned long long lim[2]; if (astro_syscall4(302,0,7,0,(long)lim)!=0 || lim[0]!=1024) return fail("prlimit64 NOFILE");
    long res[2]; if (astro_syscall3(229,1,(long)res,0)!=0) return fail("clock_getres");
    long nap[2]={0,1000000}; if (astro_syscall4(230,1,0,(long)nap,0)!=0) return fail("clock_nanosleep");
    fd=astro_open("/tmp/abi-test/data",2); if(fd<0) return fail("reopen rw");
    char two[2];
    if (astro_syscall4(17,fd,(long)two,2,1)!=2 || two[0]!='b') return fail("pread64");
    if (astro_syscall4(18,fd,(long)"Z",1,2)!=1) return fail("pwrite64");
    if (astro_syscall4(17,fd,(long)two,1,2)!=1 || two[0]!='Z') return fail("pread64 after pwrite");
    if (astro_syscall3(77,fd,2,0)!=0) return fail("ftruncate shrink");
    if (astro_syscall3(5,fd,(long)st,0)<0 || st[6]!=2) return fail("fstat after ftruncate");
    struct { void *base; size_t len; } iov[2]; char r1, r2;
    iov[0].base=&r1; iov[0].len=1; iov[1].base=&r2; iov[1].len=1;
    if (astro_syscall3(19,fd,(long)iov,2)!=2 || r1!='a' || r2!='b') return fail("readv");
    int dup_fd=(int)astro_syscall3(292,fd,20,0); if (dup_fd!=20) return fail("dup3");
    if (astro_syscall3(292,fd,fd,0)!=-22) return fail("dup3 same fd");
    astro_close(dup_fd); astro_close(fd);
    if (astro_syscall3(82,(long)"/tmp/abi-test/data",(long)"/tmp/abi-test/moved",0)!=0) return fail("rename");
    if (astro_access("/tmp/abi-test/data",0)==0) return fail("rename removed old name");
    if (astro_syscall3(87,(long)"/tmp/abi-test/moved",0,0)!=0) return fail("unlink");
    if (astro_syscall3(87,(long)"/tmp/abi-test",0,0)!=-21) return fail("unlink dir is EISDIR");
    int ifd=(int)astro_syscall3(294,0x800,0,0); if(ifd<0) return fail("inotify_init1");
    if(astro_syscall3(254,ifd,(long)"/tmp/abi-test",0x100)<0) return fail("inotify_add_watch");
    int watched=astro_open("/tmp/abi-test/inotify-item",0x41); if(watched<0) return fail("create watched file"); astro_close(watched);
    unsigned char iev[64]; if(astro_read(ifd,iev,sizeof iev)<16 || *(unsigned *)(iev+4)!=0x100) return fail("inotify create event");
    astro_close(ifd);
    int efd=(int)astro_syscall3(290,0,0x800,0); if(efd<0) return fail("eventfd2");
    int epfd=(int)astro_syscall3(291,0x80000,0,0); if(epfd<0) return fail("epoll_create1");
    if(astro_syscall3(72,epfd,1,0)!=1) return fail("epoll CLOEXEC");
    struct __attribute__((packed)) { unsigned events; unsigned long long data; } interest={0x80000001u,0x1122334455667788ull}, ready={0,0};
    if(astro_syscall4(233,epfd,1,efd,(long)&interest)!=0) return fail("epoll_ctl ADD edge");
    unsigned long long counter=1;
    if(astro_write(efd,&counter,8)!=8) return fail("eventfd write");
    long nready=astro_syscall4(232,epfd,(long)&ready,1,0); if(nready!=1) return fail("epoll wait returns event"); if(ready.data!=interest.data) return fail("epoll event data"); if(!(ready.events&1)) return fail("epoll readable flag");
    if(astro_syscall4(232,epfd,(long)&ready,1,0)!=0) return fail("epoll edge repeated without transition");
    if(astro_read(efd,&counter,8)!=8 || counter!=1) return fail("eventfd read/reset");
    if(astro_syscall4(232,epfd,(long)&ready,1,0)!=0) return fail("epoll edge clear");
    counter=2; if(astro_write(efd,&counter,8)!=8 || astro_syscall4(232,epfd,(long)&ready,1,0)!=1) return fail("epoll edge rearm after clear");
    astro_close(efd); astro_close(epfd);
    unsigned params[30]={0}; int ring=(int)astro_syscall3(425,2,(long)params,0); if(ring<0) return fail("io_uring_setup");
    unsigned *sq=(unsigned*)syscall6(9,0,4096,3,1,ring,0), *cq=(unsigned*)syscall6(9,0,4096,3,1,ring,0x8000000);
    unsigned char *sqes=(unsigned char*)syscall6(9,0,4096,3,1,ring,0x10000000);
    if((long)sq<0||(long)cq<0||(long)sqes<0) return fail("io_uring mmap");
    sqes[0]=0; *(unsigned long long*)(sqes+32)=0xabcdef0123456789ull; *(unsigned*)(sq+64)=0; *(unsigned*)(sq+1)=1;
    long submitted=astro_syscall4(426,ring,1,0,0); if(submitted!=1) return fail("io_uring submit");
    if(*(unsigned*)(cq+1)!=1) return fail("io_uring CQ tail");
    if(*(unsigned long long*)((unsigned char*)cq+64)!=0xabcdef0123456789ull) return fail("io_uring CQ user_data");
    if(*(int*)((unsigned char*)cq+72)!=0) return fail("io_uring CQ result");
    int nullfd=astro_open("/dev/null",1); if(nullfd<0) return fail("open null for io_uring");
    sqes[64]=23; *(int*)(sqes+68)=nullfd; *(unsigned long long*)(sqes+80)=(unsigned long long)"w"; *(unsigned*)(sqes+88)=1; *(unsigned long long*)(sqes+96)=7;
    *(unsigned*)((unsigned char*)sq+68)=1; *(unsigned*)(sq+1)=2; submitted=astro_syscall4(426,ring,1,0,0); if(submitted!=1) return fail("io_uring WRITE submit");
    if(*(unsigned*)(cq+1)!=2) return fail("io_uring WRITE CQ tail");
    int wrres=*(int*)((unsigned char*)cq+88); if(wrres!=1) { if(wrres==-9) return fail("io_uring WRITE EBADF"); if(wrres==-14) return fail("io_uring WRITE EFAULT"); if(wrres==0) return fail("io_uring WRITE returned zero"); return fail("io_uring WRITE result"); }
    astro_close(nullfd); *(unsigned*)cq=2; astro_close(ring);
    astro_write(2,"PASS: basic syscall checks\n",27);
    return 0;
}
