// Give each worker its first connection and the same listening socket. Even
// failed startup consumes that request, without a respawn loop or nginx exit.
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <signal.h>
#include <stdio.h>
#include <sys/wait.h>
#include <unistd.h>

static volatile sig_atomic_t worker;

static void stop(int sig) {
    if (worker > 0)
        kill(worker, sig);
    _exit(0);
}

int main(int argc, char **argv) {
    if (argc < 2)
        return 1;
    signal(SIGTERM, stop);
    signal(SIGINT, stop);

    struct sockaddr_in addr = {.sin_family = AF_INET, .sin_port = htons(7681)};
    int fd = socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0);
    int reuse = 1;
    if (fd < 0 || setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, sizeof(reuse)) ||
        bind(fd, (struct sockaddr *)&addr, sizeof(addr)) || listen(fd, SOMAXCONN)) {
        perror("listen on 7681");
        return 1;
    }

    for (;;) {
        // libuv enables nonblocking mode on the shared socket in the worker.
        if (fcntl(fd, F_SETFL, 0) < 0)
            return 1;
        int client = accept4(fd, NULL, NULL, SOCK_NONBLOCK);
        if (client < 0) {
            if (errno == EINTR || errno == ECONNABORTED)
                continue;
            // A pending network error or resource shortage must not take
            // down the nginx supervisor. Avoid spinning on persistent errors.
            perror("accept");
            usleep(100000);
            continue;
        }
        worker = fork();
        if (worker < 0) {
            perror("fork");
            close(client);
            usleep(100000);
            continue;
        }
        if (!worker) {
            // The worker takes stdin as the listener and fd 3 as its first client.
            if (dup2(fd, STDIN_FILENO) < 0 || dup2(client, 3) < 0)
                _exit(1);
            if (client != 3)
                close(client);
            execv(argv[1], argv + 1);
            perror("exec ttyd");
            _exit(1);
        }
        close(client);
        while (waitpid(worker, NULL, 0) < 0) {
            if (errno != EINTR)
                return 1;
        }
        worker = 0;
    }
}
