#include "server/ipc_server_interface.h"

int main(int argc, char *argv[]) {
    ipc_server_main_info info{};
    // By default the server stops on any input on stdin. The session is
    // stopped with SIGTERM instead, and its stdin may be /dev/null.
    info.no_stdin = true;
    return ipc_server_main(argc, argv, &info);
}
