#include "kestrel-session-bridge/lib.h"

#include "server/ipc_server.h"
#include "server/ipc_server_interface.h"

#include <csignal>
#include <cstdint>
#include <mutex>
#include <pthread.h>
#include <thread>

namespace {

// Monado's signal handlers reset to the default action after the first signal, so a second
// SIGTERM while the service stops would kill it and leave its IPC socket behind. They are also
// installed only after a headset has connected. Instead, SIGTERM and SIGINT stay blocked in every
// thread and one thread takes each of them with sigwait.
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
    } else {
        kestrel::cancel_session_start();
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
}

void client_disconnected(ipc_server *s, uint32_t client_id, void * /*data*/) {
    IPC_INFO(s, "Client %u disconnected", client_id);
}

bool stop_requested() {
    std::lock_guard lock(stopper.mutex);
    return stopper.requested;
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
    // A stop while waiting for a headset makes the start fail on purpose.
    return stop_requested() ? 0 : ret;
}
