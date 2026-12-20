#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int failures;
static _Atomic int shared_counter;
static _Atomic int signal_ready;
static volatile sig_atomic_t process_signal_count;
static volatile sig_atomic_t thread_signal_count;
static volatile sig_atomic_t alt_signal_count;
static volatile sig_atomic_t alt_stack_seen;
static volatile sig_atomic_t alt_stack_flag_seen;
static _Thread_local int tls_value;
static pid_t thread_tids[3];
static void *alt_stack_base;
static size_t alt_stack_size;

static void check(int ok, const char *what) {
    printf("%s %s\n", ok ? "PASS" : "FAIL", what);
    fflush(stdout);
    if (!ok) failures++;
}

static void on_process_signal(int signo) {
    (void)signo;
    process_signal_count++;
}

static void on_thread_signal(int signo) {
    (void)signo;
    thread_signal_count++;
}

static void on_alt_signal(int signo) {
    (void)signo;
    unsigned char marker;
    uintptr_t address = (uintptr_t)&marker;
    uintptr_t low = (uintptr_t)alt_stack_base;
    if (address >= low && address < low + alt_stack_size) alt_stack_seen = 1;
    stack_t current;
    if (sigaltstack(NULL, &current) == 0 && (current.ss_flags & SS_ONSTACK)) alt_stack_flag_seen = 1;
    alt_signal_count++;
}

static void *thread_worker(void *arg) {
    intptr_t index = (intptr_t)arg;
    tls_value = (int)index + 100;
    if (index >= 0 && index < 3) thread_tids[index] = (pid_t)syscall(SYS_gettid);
    for (int i = 0; i < 5000; ++i) atomic_fetch_add(&shared_counter, 1);
    return (void *)(uintptr_t)(((uintptr_t)tls_value << 16) | (uintptr_t)(index + 1));
}

static void *process_signal_worker(void *unused) {
    (void)unused;
    sigset_t set;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    pthread_sigmask(SIG_UNBLOCK, &set, NULL);
    atomic_store(&signal_ready, 1);
    struct timespec nap = { .tv_sec = 0, .tv_nsec = 10000000 };
    for (int i = 0; i < 100 && process_signal_count == 0; ++i) nanosleep(&nap, NULL);
    return (void *)(uintptr_t)process_signal_count;
}

static void *nanosleep_worker(void *unused) {
    (void)unused;
    atomic_store(&signal_ready, 1);
    struct timespec nap = { .tv_sec = 5, .tv_nsec = 0 }, remaining;
    errno = 0;
    int rc = nanosleep(&nap, &remaining);
    return (void *)(uintptr_t)(rc == -1 && errno == EINTR
        && remaining.tv_sec >= 0 && remaining.tv_sec < 5
        && (remaining.tv_sec != 0 || remaining.tv_nsec > 0));
}

struct pipe_wait_args { int fd; };
static void *pipe_wait_worker(void *arg) {
    struct pipe_wait_args *args = arg;
    atomic_store(&signal_ready, 1);
    char byte;
    errno = 0;
    ssize_t rc = read(args->fd, &byte, 1);
    return (void *)(uintptr_t)(rc == -1 && errno == EINTR);
}

static void *exit_group_worker(void *unused) {
    (void)unused;
    for (;;) sched_yield();
    __builtin_unreachable();
}

static void *exec_from_thread(void *arg) {
    const char *self = arg;
    char *const argv[] = { (char *)self, (char *)"--de-threaded-exec", NULL };
    char *const envp[] = { NULL };
    execve(self, argv, envp);
    _exit(81);
}

static int run_abi_child(void) {
    pid_t pid = fork();
    if (pid == 0) {
        char *const argv[] = { (char *)"/bin/abi-test", NULL };
        char *const envp[] = { NULL };
        execve(argv[0], argv, envp);
        _exit(82);
    }
    if (pid < 0) return 0;
    int status = 0;
    return waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static int run_static_pie_child(void) {
    pid_t pid = fork();
    if (pid == 0) {
        char *const child_argv[] = { (char *)"/bin/static-pie-test", NULL };
        execve(child_argv[0], child_argv, environ);
        _exit(93);
    }
    int status = 0;
    return pid > 0 && waitpid(pid, &status, 0) == pid &&
        WIFEXITED(status) && WEXITSTATUS(status) == 0;
}

static int test_file_mappings(void) {
    const char *path = "/tmp/astro-mmap-regression";
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0) return 0;
    const char original[] = "file-backed-map";
    int ok = write(fd, original, sizeof original) == (ssize_t)sizeof original
        && ftruncate(fd, 4096) == 0;
    char *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    ok &= shared != MAP_FAILED && strcmp(shared, original) == 0;
    if (shared != MAP_FAILED) {
        strcpy(shared, "shared-msync");
        ok &= msync(shared, 4096, MS_SYNC) == 0;
        char verify[32] = {0};
        ok &= pread(fd, verify, sizeof verify, 0) > 0 && strcmp(verify, "shared-msync") == 0;
        strcpy(shared, "shared-unmap");
        ok &= munmap(shared, 4096) == 0;
        memset(verify, 0, sizeof verify);
        ok &= pread(fd, verify, sizeof verify, 0) > 0 && strcmp(verify, "shared-unmap") == 0;
    }

    char *private_map = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
    ok &= private_map != MAP_FAILED;
    if (private_map != MAP_FAILED) {
        strcpy(private_map, "private-copy");
        ok &= msync(private_map, 4096, MS_SYNC) == 0;
        char verify[32] = {0};
        ok &= pread(fd, verify, sizeof verify, 0) > 0 && strcmp(verify, "shared-unmap") == 0;
        ok &= munmap(private_map, 4096) == 0;
    }
    void *bad_offset = mmap(NULL, 4096, PROT_READ, MAP_PRIVATE, fd, 1);
    ok &= bad_offset == MAP_FAILED && errno == EINVAL;
    int ro = open(path, O_RDONLY);
    if (ro >= 0) {
        void *bad_shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, ro, 0);
        ok &= bad_shared == MAP_FAILED && errno == EACCES;
        close(ro);
    } else ok = 0;
    close(fd);
    unlink(path);
    return ok;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "--de-threaded-exec") == 0) {
        puts("PASS exec from a nonleader thread replaced the process image");
        return 0;
    }

    pid_t pid = getpid();
    pid_t tid = (pid_t)syscall(SYS_gettid);
    check(pid > 0 && tid == pid, "leader getpid/gettid identity");

    pthread_t threads[3];
    int create_ok = 1;
    for (intptr_t i = 0; i < 3; ++i) create_ok &= pthread_create(&threads[i], NULL, thread_worker, (void *)i) == 0;
    void *results[3] = {0};
    int join_ok = create_ok;
    for (int i = 0; i < 3; ++i) join_ok &= pthread_join(threads[i], &results[i]) == 0;
    check(join_ok && atomic_load(&shared_counter) == 15000, "pthread create/join shares memory and futex wakeups");
    check((uintptr_t)results[0] == ((100u << 16) | 1u)
          && (uintptr_t)results[1] == ((101u << 16) | 2u)
          && (uintptr_t)results[2] == ((102u << 16) | 3u),
          "thread return values and TLS survive thread exit");
    check(tls_value == 0 && thread_tids[0] != pid && thread_tids[1] != pid
          && thread_tids[2] != pid && thread_tids[0] != thread_tids[1]
          && thread_tids[1] != thread_tids[2] && thread_tids[0] != thread_tids[2],
          "TIDs differ while getpid and TLS remain process-scoped");
    check(getpid() == pid && (pid_t)syscall(SYS_gettid) == tid, "thread exit leaves the process and leader alive");

    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_handler = on_process_signal;
    sigemptyset(&action.sa_mask);
    check(sigaction(SIGUSR1, &action, NULL) == 0, "install process signal handler");
    sigset_t set, old;
    sigemptyset(&set);
    sigaddset(&set, SIGUSR1);
    pthread_sigmask(SIG_BLOCK, &set, &old);
    pthread_t signal_thread;
    atomic_store(&signal_ready, 0);
    int signal_create = pthread_create(&signal_thread, NULL, process_signal_worker, NULL) == 0;
    for (int i = 0; i < 100 && !atomic_load(&signal_ready); ++i) sched_yield();
    int sent = kill(getpid(), SIGUSR1) == 0;
    void *signal_result = NULL;
    int signal_join = signal_create && pthread_join(signal_thread, &signal_result) == 0;
    pthread_sigmask(SIG_SETMASK, &old, NULL);
    check(sent && signal_join && process_signal_count == 1 && (uintptr_t)signal_result == 1,
          "process-directed signal selects an unblocked thread");

    memset(&action, 0, sizeof action);
    action.sa_handler = on_thread_signal;
    sigemptyset(&action.sa_mask);
    sigaction(SIGUSR2, &action, NULL);
    pthread_t sleeper;
    atomic_store(&signal_ready, 0);
    int sleeper_create = pthread_create(&sleeper, NULL, nanosleep_worker, NULL) == 0;
    for (int i = 0; i < 100 && !atomic_load(&signal_ready); ++i) sched_yield();
    struct timespec short_nap = { .tv_sec = 0, .tv_nsec = 20000000 };
    nanosleep(&short_nap, NULL);
    int targeted = sleeper_create && pthread_kill(sleeper, SIGUSR2) == 0;
    void *sleep_result = NULL;
    int sleeper_join = sleeper_create && pthread_join(sleeper, &sleep_result) == 0;
    check(targeted && sleeper_join && (uintptr_t)sleep_result == 1 && thread_signal_count == 1,
          "tgkill delivers to one thread and interrupts nanosleep with EINTR");

    int pipefd[2];
    int pipe_ok = pipe(pipefd) == 0;
    struct pipe_wait_args pipe_args = { .fd = pipefd[0] };
    pthread_t pipe_thread;
    atomic_store(&signal_ready, 0);
    int pipe_thread_ok = pipe_ok && pthread_create(&pipe_thread, NULL, pipe_wait_worker, &pipe_args) == 0;
    for (int i = 0; i < 100 && !atomic_load(&signal_ready); ++i) sched_yield();
    nanosleep(&short_nap, NULL);
    int pipe_signal = pipe_thread_ok && pthread_kill(pipe_thread, SIGUSR2) == 0;
    void *pipe_result = NULL;
    int pipe_join = pipe_thread_ok && pthread_join(pipe_thread, &pipe_result) == 0;
    if (pipe_ok) { close(pipefd[0]); close(pipefd[1]); }
    check(pipe_signal && pipe_join && (uintptr_t)pipe_result == 1,
          "caught signal interrupts a blocking pipe read");

    alt_stack_size = 64 * 1024;
    alt_stack_base = mmap(NULL, alt_stack_size, PROT_READ | PROT_WRITE,
                          MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int alt_ok = alt_stack_base != MAP_FAILED;
    if (alt_ok) {
        stack_t stack = { .ss_sp = alt_stack_base, .ss_size = alt_stack_size, .ss_flags = 0 };
        alt_ok &= sigaltstack(&stack, NULL) == 0;
        memset(&action, 0, sizeof action);
        action.sa_handler = on_alt_signal;
        action.sa_flags = SA_ONSTACK;
        sigemptyset(&action.sa_mask);
        alt_ok &= sigaction(SIGTERM, &action, NULL) == 0;
        alt_ok &= raise(SIGTERM) == 0;
        alt_ok &= alt_signal_count == 1 && alt_stack_seen && alt_stack_flag_seen;
        stack_t disable = { .ss_flags = SS_DISABLE };
        alt_ok &= sigaltstack(&disable, NULL) == 0;
        alt_ok &= munmap(alt_stack_base, alt_stack_size) == 0;
    }
    check(alt_ok, "SA_ONSTACK runs on the configured alternate stack");

    check(test_file_mappings(), "file-backed MAP_SHARED/MSYNC, MAP_PRIVATE, and unmap writeback");
    check(run_abi_child(), "automated syscall compatibility suite");
    check(run_static_pie_child(), "static PIE relative relocation and exec");

    pid = fork();
    if (pid == 0) {
        pthread_t sibling;
        if (pthread_create(&sibling, NULL, exit_group_worker, NULL) != 0) _exit(90);
        syscall(SYS_exit_group, 42);
        _exit(91);
    }
    int status = 0;
    int group_exit_ok = pid > 0 && waitpid(pid, &status, 0) == pid
        && WIFEXITED(status) && WEXITSTATUS(status) == 42;
    check(group_exit_ok, "exit_group terminates every sibling thread");

    if (failures != 0) {
        fprintf(stderr, "system regression failed: %d check(s)\n", failures);
        return 1;
    }
    puts("PASS all pre-exec system regression checks");
    fflush(stdout);

    pthread_t exec_thread;
    if (pthread_create(&exec_thread, NULL, exec_from_thread, argv[0]) != 0) return 92;
    for (;;) pause();
}
