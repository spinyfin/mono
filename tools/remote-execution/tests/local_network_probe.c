// Hardware comparison only: sign both builds with the same Developer ID.
// Run under the release helper's temporary LaunchAgent, never as root.
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (getuid() == 0 || geteuid() == 0 || argc != 3 || strcmp(argv[1], "--tcp-probe") != 0) {
        fprintf(stderr, "Run as the worker user with --tcp-probe IPv4:50051\n");
        return 2;
    }
    char host[INET_ADDRSTRLEN];
    unsigned int port = 0;
    char trailing;
    if (sscanf(argv[2], "%15[^:]:%u%c", host, &port, &trailing) != 2 || port != 50051) {
        return 2;
    }
    struct sockaddr_in address = {.sin_family = AF_INET, .sin_port = htons((unsigned short)port)};
    if (inet_pton(AF_INET, host, &address.sin_addr) != 1) {
        return 2;
    }
    struct timespec started;
    clock_gettime(CLOCK_MONOTONIC, &started);
    for (;;) {
        int fd = socket(AF_INET, SOCK_STREAM, 0);
        if (fd < 0 || fcntl(fd, F_SETFL, O_NONBLOCK) < 0) {
            perror("socket");
            return 1;
        }
        int status = connect(fd, (struct sockaddr *)&address, sizeof(address));
        if (status < 0 && errno == EINPROGRESS) {
            struct pollfd wait = {.fd = fd, .events = POLLOUT};
            status = poll(&wait, 1, 1000);
            if (status > 0) {
                int error = 0;
                socklen_t size = sizeof(error);
                status = getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &size);
                if (status == 0 && error != 0) {
                    errno = error;
                    status = -1;
                }
            } else {
                errno = status == 0 ? ETIMEDOUT : errno;
                status = -1;
            }
        }
        if (status < 0) {
            perror("connect");
            close(fd);
            struct timespec now;
            clock_gettime(CLOCK_MONOTONIC, &now);
            if (now.tv_sec - started.tv_sec >= 16) {
                return 1;
            }
            sleep(1);
            continue;
        }
        printf("NATIVELINK_TCP_OK %s\n", argv[2]);
        close(fd);
        return 0;
    }
}
