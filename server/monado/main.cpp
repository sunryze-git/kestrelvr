#include "kestrel-session-bridge/lib.h"

#include "server/ipc_server.h"
#include "server/ipc_server_interface.h"
#include "util/u_file.h"
#include "util/u_logging.h"
#include "xrt/xrt_config_build.h"

#include <cerrno>
#include <csignal>
#include <cstdint>
#include <mutex>
#include <pthread.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <thread>
#include <unistd.h>

namespace {

// Monado's signal handlers reset to the default action after the first signal, so a second
// SIGTERM while the service stops would kill it and leave its IPC socket behind. Instead, SIGTERM
// and SIGINT stay blocked in every thread and one thread takes each of them with sigwait.
struct Stopper {
    std::mutex mutex;
    ipc_server *server = nullptr;
    bool requested = false;
};

Stopper stopper;

void request_stop() {
    std::lock_guard lock(stopper.mutex);
    stopper.requested = true;
    if (stopper.server != nullptr) {
        ipc_server_stop(stopper.server);
    }
}

void handle_signals(sigset_t signals) {
    for (;;) {
        int signal = 0;
        if (sigwait(&signals, &signal) == 0) {
            request_stop();
        }
    }
}

void init_failed(xrt_result_t /*xret*/, void * /*data*/) {
    // Monado has logged the step that failed.
}

void mainloop_entering(ipc_server *s, xrt_instance * /*xinst*/, void * /*data*/) {
    std::lock_guard lock(stopper.mutex);
    stopper.server = s;
    if (stopper.requested) {
        ipc_server_stop(s);
    }
    IPC_INFO(s, "The service has started; apps can connect");
}

void mainloop_leaving(ipc_server * /*s*/, xrt_instance * /*xinst*/, void * /*data*/) {
    std::lock_guard lock(stopper.mutex);
    stopper.server = nullptr;
}

void client_connected(ipc_server *s, uint32_t client_id, void * /*data*/) {
    IPC_INFO(s, "Client %u connected", client_id);
    kestrel::app_connected();
}

void client_disconnected(ipc_server *s, uint32_t client_id, void * /*data*/) {
    IPC_INFO(s, "Client %u disconnected", client_id);
    kestrel::app_disconnected();
}

bool stop_requested() {
    std::lock_guard lock(stopper.mutex);
    return stopper.requested;
}

// A killed session leaves its IPC socket behind, and Monado does not start while the file exists.
// Only a socket without a listener refuses a connection, so a running service keeps its own.
void remove_stale_socket() {
    sockaddr_un address{};
    address.sun_family = AF_UNIX;
    int length = u_file_get_path_in_runtime_dir(XRT_IPC_MSG_SOCK_FILENAME, address.sun_path,
                                                sizeof(address.sun_path));
    if (length <= 0 || static_cast<size_t>(length) >= sizeof(address.sun_path)) {
        return; // Monado reports the path when it creates the socket.
    }
    int probe = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (probe < 0) {
        return;
    }
    if (connect(probe, reinterpret_cast<sockaddr *>(&address), sizeof(address)) < 0 &&
        errno == ECONNREFUSED && unlink(address.sun_path) == 0) {
        U_LOG_W("Removed %s, which a killed session left behind", address.sun_path);
    }
    close(probe);
}

} // namespace

int main() {
    sigset_t signals;
    sigemptyset(&signals);
    sigaddset(&signals, SIGTERM);
    sigaddset(&signals, SIGINT);
    // Every thread started after this, Monado's and the Rust core's, inherits the mask.
    pthread_sigmask(SIG_BLOCK, &signals, nullptr);
    std::thread(handle_signals, signals).detach();

    remove_stale_socket();

    ipc_server_main_info info{};
    // By default the server stops on any input on stdin. The session is
    // stopped with SIGTERM instead, and its stdin may be /dev/null.
    info.no_stdin = true;
    const ipc_server_callbacks callbacks{
        .init_failed = init_failed,
        .mainloop_entering = mainloop_entering,
        .mainloop_leaving = mainloop_leaving,
        .client_connected = client_connected,
        .client_disconnected = client_disconnected,
    };
    int ret = ipc_server_main_common(&info, &callbacks, nullptr);
    // A stop before the main loop makes the start fail on purpose.
    return stop_requested() ? 0 : ret;
}
