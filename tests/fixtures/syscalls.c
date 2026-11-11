/* Exercises the syscall variants the tracer must understand. Run from the
 * project root of a prepared fixture directory. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <linux/openat2.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static void *thread_main(void *arg) {
    (void)arg;
    close(open("thread.txt", O_RDONLY));
    return NULL;
}

int main(void) {
    struct stat st;
    struct statx sx;

    /* dirfd-relative open */
    int dir = open("sub", O_RDONLY | O_DIRECTORY);
    int inner = openat(dir, "inner.txt", O_RDONLY);
    if (dir < 0 || inner < 0) return 1;

    /* fstat is newfstatat(fd, "", AT_EMPTY_PATH): must record nothing */
    if (fstat(inner, &st) != 0) return 2;
    if (statx(inner, "", AT_EMPTY_PATH, STATX_BASIC_STATS, &sx) != 0) return 3;

    /* openat2 keeps its flags in a struct */
    struct open_how how = {.flags = O_RDONLY};
    if (syscall(SYS_openat2, AT_FDCWD, "viaopenat2.txt", &how, sizeof how) < 0) return 4;
    struct open_how how_w = {.flags = O_WRONLY | O_CREAT, .mode = 0644};
    if (syscall(SYS_openat2, AT_FDCWD, "out2.txt", &how_w, sizeof how_w) < 0) return 5;

    /* failed lookups are dependencies too */
    statx(AT_FDCWD, "statx-missing", 0, STATX_BASIC_STATS, &sx);

    /* relative paths follow the working directory, including `..` */
    if (chdir("sub") != 0) return 6;
    close(open("../up.txt", O_RDONLY));
    close(open("rel.txt", O_RDONLY));
    access("acc.txt", R_OK);

    /* threads share the process's scope */
    pthread_t th;
    pthread_create(&th, NULL, thread_main, NULL);
    pthread_join(th, NULL);

    /* a child opens its own scope */
    pid_t pid = fork();
    if (pid == 0) {
        stat("/.lazy-rspec/mark/begin/child-one", &st);
        close(open("child.txt", O_RDONLY));
        _exit(0);
    }
    waitpid(pid, NULL, 0);
    stat("/.lazy-rspec/mark/end/child-one", &st);

    /* after the scope ends, the parent is still in the root scope */
    close(open("after.txt", O_RDONLY));

    close(open("out.txt", O_WRONLY | O_CREAT, 0644));
    return 0;
}
