/* Floods each child with signals while it makes traced syscalls.
 *
 * The handler is installed with SA_RESTART, so when a signal interrupts a
 * syscall that is waiting for the supervisor, the kernel restarts it and the
 * supervisor is notified a second time. The child must see no error, and the
 * supervisor must cope with every notification, markers included, arriving
 * more than once. */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>

static void on_alarm(int sig) { (void)sig; }

int main(void) {
    struct sigaction sa = {0};
    sa.sa_handler = on_alarm;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGALRM, &sa, NULL);

    for (int i = 0; i < 20; i++) {
        char path[96];
        struct stat st;
        pid_t pid = fork();
        if (pid == 0) {
            /* One signal every 200 microseconds. */
            struct itimerval every = {{0, 200}, {0, 200}};
            setitimer(ITIMER_REAL, &every, NULL);

            snprintf(path, sizeof path, "/.lazy-rspec/mark/begin/scope-%d", i);
            stat(path, &st);
            for (int j = 0; j < 300; j++) {
                snprintf(path, sizeof path, "data/%d.txt", i);
                int fd = open(path, O_RDONLY);
                if (fd < 0) _exit(2);
                close(fd);
                snprintf(path, sizeof path, "missing-%d", i);
                if (stat(path, &st) == 0 || errno != ENOENT) _exit(3);
            }
            _exit(0);
        }
        int status;
        if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            fprintf(stderr, "child %d failed with status %d\n", i, status);
            return 1;
        }
        snprintf(path, sizeof path, "/.lazy-rspec/mark/end/scope-%d", i);
        stat(path, &st);
    }
    return 0;
}
