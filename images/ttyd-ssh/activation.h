// Included in ttyd's server.c. The listener retains the socket while this
// worker uses the normal libwebsockets HTTP, TLS and WebSocket handlers.
#include <fcntl.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <sys/socket.h>
#include <unistd.h>

static uv_poll_t listener;
static uv_timer_t idle;
static uv_timer_t retry_accept;
static unsigned connections;

static bool inherited_listener(void) {
    int listening;
    socklen_t len = sizeof(listening);
    return !getsockopt(STDIN_FILENO, SOL_SOCKET, SO_ACCEPTCONN, &listening, &len) && listening;
}

static void on_idle(uv_timer_t *timer) {
    exit(0);
}

// Count sockets, not only WebSockets: the page, /token and even unsuccessful
// TLS handshakes must release the worker without interrupting another client.
static int track_connections(struct lws *wsi, enum lws_callback_reasons reason,
                             void *user, void *in, size_t len) {
    if (listener.data) {
        if (reason == LWS_CALLBACK_WSI_CREATE) {
            ++connections;
            uv_timer_stop(&idle);
        } else if (reason == LWS_CALLBACK_WSI_DESTROY && --connections == 0) {
            uv_timer_start(&idle, on_idle, 2000, 0);
        }
    }
    return callback_http(wsi, reason, user, in, len);
}

// Match libwebsockets' normal accept path for interactive terminal writes.
static void adopt_client(struct lws_vhost *vhost, int client) {
    int enabled = 1;
    if (setsockopt(client, IPPROTO_TCP, TCP_NODELAY, &enabled, sizeof(enabled)) < 0) {
        perror("TCP_NODELAY");
        close(client);
        return;
    }
    lws_adopt_socket_vhost(vhost, client);
}

static void resume_accept(uv_timer_t *timer);

static void on_readable(uv_poll_t *handle, int status, int events) {
    if (status < 0) {
        lwsl_err("listener: %s\n", uv_strerror(status));
        exit(1);
    }
    int client = accept4(STDIN_FILENO, NULL, NULL, SOCK_NONBLOCK | SOCK_CLOEXEC);
    if (client >= 0)
        adopt_client(handle->data, client);
    else if (errno != EAGAIN && errno != EINTR && errno != ECONNABORTED) {
        perror("accept");
        // A full fd table leaves the listener readable. Back off without
        // blocking I/O on the open terminals.
        uv_poll_stop(handle);
        uv_timer_start(&retry_accept, resume_accept, 100, 0);
    }
}

static void resume_accept(uv_timer_t *timer) {
    uv_poll_start(&listener, UV_READABLE, on_readable);
}

static int watch_listener(struct lws_vhost *vhost) {
    if (fcntl(STDIN_FILENO, F_SETFD, FD_CLOEXEC) < 0 ||
        fcntl(3, F_SETFD, FD_CLOEXEC) < 0 ||
        uv_poll_init(server->loop, &listener, STDIN_FILENO) ||
        uv_timer_init(server->loop, &retry_accept) ||
        uv_timer_init(server->loop, &idle))
        return -1;
    listener.data = vhost;
    uv_timer_start(&idle, on_idle, 2000, 0);
    adopt_client(vhost, 3);
    return uv_poll_start(&listener, UV_READABLE, on_readable);
}
