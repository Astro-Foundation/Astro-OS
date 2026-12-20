/* libc-level smoke test for AstroOS (build with musl-gcc -static, see build-musl.sh).
 *
 *   ./programs/build-musl.sh && INIT_BIN=$PWD/programs/musl-test ./run.sh
 *
 * Every check prints PASS/FAIL and the run continues, so one log shows all
 * the gaps. Unimplemented syscalls also appear as `Syscall:Unknown nr=...`
 * in the kernel log.
 */
#define _GNU_SOURCE
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <errno.h>
#include <signal.h>
#include <spawn.h>
#include <time.h>
#include <dirent.h>
#include <termios.h>
#include <sys/wait.h>
#include <sys/stat.h>
#include <sys/types.h>

extern char **environ;
static int failures;

static void check(int ok, const char *what) {
    printf("%s %s", ok ? "PASS" : "FAIL", what);
    if (!ok && errno) printf(" (errno %d: %s)", errno, strerror(errno));
    printf("\n");
    fflush(stdout);
    if (!ok) failures++;
    errno = 0;
}

static volatile sig_atomic_t got_usr1;
static void on_usr1(int sig) { (void)sig; got_usr1++; }

static int cmp_int(const void *a, const void *b) { return *(const int *)a - *(const int *)b; }

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--child") == 0) {
        printf("spawned child: arg=%s env=%s\n", argc > 2 ? argv[2] : "?", getenv("ASTRO_TEST") ? getenv("ASTRO_TEST") : "?");
        return 9;
    }

    printf("musl-test: pid %d, argc %d\n", (int)getpid(), argc);

    /* ---- memory and stdio ---- */
    char buf[128];
    snprintf(buf, sizeof buf, "%d-%s-%05.1f", 42, "x", 3.14159);
    check(strcmp(buf, "42-x-003.1") == 0, "snprintf");
    size_t big = 4u << 20;
    char *m = malloc(big);
    check(m != NULL, "malloc 4 MiB");
    if (m) { memset(m, 0xAB, big); check((unsigned char)m[big - 1] == 0xAB, "touch every page"); m = realloc(m, big * 2); check(m && (unsigned char)m[big - 1] == 0xAB, "realloc keeps data"); free(m); }
    int nums[] = { 5, 3, 9, 1, 7 };
    qsort(nums, 5, sizeof nums[0], cmp_int);
    check(nums[0] == 1 && nums[4] == 9, "qsort");
    check(environ != NULL, "environ present");

    /* ---- files and directories ---- */
    mkdir("/tmp", 0777);
    FILE *f = fopen("/tmp/musl-test.txt", "w+");
    check(f != NULL, "fopen /tmp/musl-test.txt");
    if (f) {
        fputs("hello file\nsecond line\n", f);
        rewind(f);
        char line[64] = {0};
        check(fgets(line, sizeof line, f) && strcmp(line, "hello file\n") == 0, "fgets from file");
        fclose(f);
        struct stat st;
        check(stat("/tmp/musl-test.txt", &st) == 0 && st.st_size == 23, "stat size");
        check(unlink("/tmp/musl-test.txt") == 0, "unlink");
    }
    DIR *d = opendir("/");
    int entries = 0;
    if (d) { while (readdir(d)) entries++; closedir(d); }
    check(entries > 0, "opendir/readdir /");
    char cwd[256], start[256];
    check(getcwd(start, sizeof start) != NULL, "getcwd");
    check(chdir("/") == 0 && getcwd(cwd, sizeof cwd) && strcmp(cwd, "/") == 0, "chdir /");
    chdir(start); /* argv[0] may be relative */

    /* ---- time ---- */
    struct timespec a, b;
    clock_gettime(CLOCK_MONOTONIC, &a);
    struct timespec nap = { 0, 20 * 1000 * 1000 };
    nanosleep(&nap, NULL);
    clock_gettime(CLOCK_MONOTONIC, &b);
    long ms = (b.tv_sec - a.tv_sec) * 1000 + (b.tv_nsec - a.tv_nsec) / 1000000;
    check(ms >= 8 && ms < 500, "nanosleep 20 ms"); /* QEMU's PIT runs ~1.7x fast, so sleeps come out short */
    check(time(NULL) > 1700000000, "time()");

    /* ---- processes ---- */
    fflush(stdout);
    pid_t pid = fork();
    if (pid == 0) _exit(7);
    int status = 0;
    check(pid > 0 && waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 7, "fork + waitpid exit status");

    int p[2];
    check(pipe(p) == 0, "pipe");
    fflush(stdout);
    pid = fork();
    if (pid == 0) {
        close(p[0]);
        dup2(p[1], 1);
        close(p[1]);
        printf("through the pipe");
        fflush(stdout);
        _exit(0);
    }
    close(p[1]);
    char got[64] = {0};
    ssize_t n = read(p[0], got, sizeof got - 1);
    close(p[0]);
    waitpid(pid, &status, 0);
    check(n > 0 && strcmp(got, "through the pipe") == 0, "fork + dup2 + pipe");

    setenv("ASTRO_TEST", "env-ok", 1);
    char *spawn_argv[] = { argv[0], "--child", "arg-ok", NULL };
    pid_t sp = 0;
    fflush(stdout);
    int rc = posix_spawn(&sp, argv[0], NULL, NULL, spawn_argv, environ);
    check(rc == 0, "posix_spawn (musl: clone + execve)");
    if (rc == 0) {
        check(waitpid(sp, &status, 0) == sp && WEXITSTATUS(status) == 9, "spawned child status 9");
    }

    fflush(stdout);
    pid = fork();
    if (pid == 0) {
        execl(argv[0], argv[0], "--child", "execl-ok", (char *)NULL);
        _exit(99);
    }
    check(waitpid(pid, &status, 0) == pid && WEXITSTATUS(status) == 9, "fork + execl");

    /* ---- signals ---- */
    struct sigaction sa;
    memset(&sa, 0, sizeof sa);
    sa.sa_handler = on_usr1;
    sigaction(SIGUSR1, &sa, NULL);
    raise(SIGUSR1);
    check(got_usr1 == 1, "sigaction + raise runs the handler");
    sigset_t block, old;
    sigemptyset(&block);
    sigaddset(&block, SIGUSR1);
    sigprocmask(SIG_BLOCK, &block, &old);
    kill(getpid(), SIGUSR1);
    int held = got_usr1 == 1;
    sigprocmask(SIG_SETMASK, &old, NULL);
    check(held && got_usr1 == 2, "blocked signal is delivered on unblock");

    fflush(stdout);
    pid = fork();
    if (pid == 0) { for (;;) pause(); }
    usleep(20000);
    kill(pid, SIGKILL);
    waitpid(pid, &status, 0);
    check((WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL) || (WIFEXITED(status) && WEXITSTATUS(status) == 137), "SIGKILL a sleeping child");

    /* ---- terminal and job control ---- */
    check(isatty(0), "isatty(0)");
    struct termios t;
    check(tcgetattr(0, &t) == 0 && (t.c_lflag & ICANON) && (t.c_lflag & ECHO), "tcgetattr: canonical + echo");
    check(tcgetpgrp(0) == getpgrp(), "tcgetpgrp(0) == getpgrp()");
    pid = fork();
    if (pid == 0) { setpgid(0, 0); _exit(getpgrp() == getpid() ? 0 : 1); }
    waitpid(pid, &status, 0);
    check(WIFEXITED(status) && WEXITSTATUS(status) == 0, "child setpgid(0,0)");
    check(getsid(0) > 0, "getsid");

    printf("musl-test: %s (%d failure%s)\n", failures ? "FAILED" : "all passed", failures, failures == 1 ? "" : "s");
    return failures ? 1 : 0;
}