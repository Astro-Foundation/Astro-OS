/* probe: calls a spread of syscalls through musl and prints ok / errno for each.
 * Use it to see what AstroOS is missing before running a bigger program.
 *   probe          run everything
 * ENOSYS means the kernel does not implement the call at all. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sched.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>
#include <dirent.h>
#include <sys/eventfd.h>
#include <sys/file.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/prctl.h>
#include <sys/random.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/statfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/times.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <sys/utsname.h>
#define FUTEX_WAKE 1

static int fails;
#define T(name, expr) do { errno = 0; long r_ = (long)(expr); \
    if (r_ < 0 && errno) { printf("%-24s FAIL  %s (%d)\n", name, strerror(errno), errno); fails++; } \
    else printf("%-24s ok\n", name); } while (0)

int main(void) {
    char path[64], path2[80], buf[64];
    struct stat st; struct statfs sfs; struct utsname un; struct timespec ts = {0, 1000000};
    struct rlimit rl; struct rusage ru; struct tms tm; struct winsize ws; struct termios tio;
    struct flock fl = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    int fds[2], x = 0;
    snprintf(path, sizeof path, "/tmp/probe.%d", (int)getpid());
    snprintf(path2, sizeof path2, "%s.2", path);

    T("uname", uname(&un));
    T("getuid", getuid());
    T("clock_gettime(MONO)", clock_gettime(CLOCK_MONOTONIC, &ts));
    T("clock_gettime(REAL)", clock_gettime(CLOCK_REALTIME, &ts));
    ts.tv_sec = 0; ts.tv_nsec = 1000000;
    T("nanosleep", nanosleep(&ts, NULL));
    T("getrandom", getrandom(buf, 16, 0));
    T("sysconf(PAGESIZE)", sysconf(_SC_PAGESIZE));
    T("sysconf(NPROC_ONLN)", sysconf(_SC_NPROCESSORS_ONLN));
    T("getrlimit(NOFILE)", getrlimit(RLIMIT_NOFILE, &rl));
    T("setrlimit(NOFILE)", setrlimit(RLIMIT_NOFILE, &rl));
    T("getrusage", getrusage(RUSAGE_SELF, &ru));
    T("times", times(&tm));
    T("prctl(SET_NAME)", prctl(PR_SET_NAME, "probe", 0, 0, 0));

    int fd = open(path, O_RDWR | O_CREAT | O_TRUNC, 0644);
    T("open(O_CREAT)", fd);
    T("write", write(fd, "hello world\n", 12));
    T("lseek", lseek(fd, 0, SEEK_SET));
    T("pread", pread(fd, buf, 5, 6));
    T("pwrite", pwrite(fd, "J", 1, 0));
    T("fstat", fstat(fd, &st));
    T("fsync", fsync(fd));
    T("fdatasync", fdatasync(fd));
    T("ftruncate", ftruncate(fd, 4));
    T("fchmod", fchmod(fd, 0600));
    T("fcntl(F_SETLK)", fcntl(fd, F_SETLK, &fl));
    T("flock", flock(fd, LOCK_EX));
    T("dup", dup(fd));
    T("mmap(file,PRIVATE)", (long)mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 0) == -1 ? -1 : 0);
    T("mmap(anon)", (long)mmap(NULL, 8192, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) == -1 ? -1 : 0);
    close(fd);
    T("stat", stat(path, &st));
    T("lstat", lstat(path, &st));
    T("chmod", chmod(path, 0644));
    T("utimensat", utimensat(AT_FDCWD, path, NULL, 0));
    T("link", link(path, path2));
    T("unlink", unlink(path2));
    T("symlink", symlink(path, path2));
    T("readlink", readlink(path2, buf, sizeof buf));
    unlink(path2);
    T("rename", rename(path, path2));
    T("statfs(/)", statfs("/", &sfs));
    T("access", access(path2, F_OK));
    unlink(path2);
    T("mkdir", mkdir(path, 0755));
    T("chdir", chdir(path));
    T("getcwd", getcwd(buf, sizeof buf) ? 0 : -1);
    if (chdir("/")) {}
    T("opendir(/)", opendir("/") ? 0 : -1);
    T("realpath(/)", realpath("/", NULL) ? 0 : -1);
    T("rmdir", rmdir(path));

    T("pipe", pipe(fds));
    T("poll", poll(&(struct pollfd){fds[0], POLLIN, 0}, 1, 0));
    T("select", select(0, NULL, NULL, NULL, &(struct timeval){0, 1000}));
    T("eventfd", eventfd(0, 0));
    T("socket(AF_INET)", socket(AF_INET, SOCK_STREAM, 0));
    T("socket(AF_UNIX)", socket(AF_UNIX, SOCK_STREAM, 0));
    T("socketpair", socketpair(AF_UNIX, SOCK_STREAM, 0, (int[2]){0, 0}));

    T("isatty(0)", isatty(0) ? 0 : -1);
    T("ioctl(TIOCGWINSZ)", ioctl(0, TIOCGWINSZ, &ws));
    T("tcgetattr", tcgetattr(0, &tio));
    T("getpgid", getpgid(0));
    T("setpgid", setpgid(0, 0));
    T("getsid", getsid(0));
    T("getgroups", getgroups(0, NULL));
    T("sigprocmask", sigprocmask(SIG_BLOCK, NULL, NULL));
    T("sigaction", sigaction(SIGUSR1, &(struct sigaction){.sa_handler = SIG_IGN}, NULL));
    T("kill(self,0)", kill(getpid(), 0));
    T("setitimer", setitimer(ITIMER_REAL, &(struct itimerval){{0, 0}, {0, 0}}, NULL));
    T("alarm", alarm(0));
    T("sched_getaffinity", sched_getaffinity(0, sizeof(cpu_set_t), &(cpu_set_t){0}));
    T("futex(WAKE)", syscall(SYS_futex, &x, FUTEX_WAKE, 1, NULL, NULL, 0));

    pid_t p = fork();
    if (p == 0) _exit(7);
    T("fork", p);
    if (p > 0) { int s = 0; T("waitpid", waitpid(p, &s, 0)); printf("%-24s %s\n", "  child exit status", WEXITSTATUS(s) == 7 ? "7 (ok)" : "WRONG"); }
    p = vfork();
    if (p == 0) _exit(0);
    T("vfork", p);
    if (p > 0) waitpid(p, NULL, 0);

    printf("\n%d call(s) failed\n", fails);
    return fails ? 1 : 0;
}