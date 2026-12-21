cmake_minimum_required(VERSION 3.28)
# Monado's libmonado target reads CMAKE_PROJECT_VERSION, so the top-level
# project needs a version.
project(kestrel-session VERSION 0.1.0 LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
# No C++20 modules are used, and the module scanner (clang-scan-deps) bypasses
# the Nix compiler wrapper and cannot find the standard headers.
set(CMAKE_CXX_SCAN_FOR_MODULES OFF)

include(FetchContent)

file(STRINGS monado-rev MONADO_REV)
set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS monado-rev)

# SOURCE_SUBDIR points at a directory without a CMakeLists.txt so that
# FetchContent only downloads Monado. Its options have to be set with
# monado_set_options, which lives in the Monado tree, before add_subdirectory.
FetchContent_Declare(
    monado
    GIT_REPOSITORY https://gitlab.freedesktop.org/monado/monado.git
    GIT_TAG ${MONADO_REV}
    SOURCE_SUBDIR fetch-only
)
FetchContent_Declare(
    corrosion
    GIT_REPOSITORY https://github.com/corrosion-rs/corrosion.git
    # v0.6.1
    GIT_TAG 1499b14e4906a2890f5cee1547c8848db261753d
)
FetchContent_MakeAvailable(monado corrosion)

include(${monado_SOURCE_DIR}/cmake/MonadoSetOptions.cmake)
monado_set_options(
    ENABLE
        XRT_HAVE_VULKAN
        XRT_MODULE_AUX_RENDER
        XRT_MODULE_AUX_SHADERS
        XRT_MODULE_COMPOSITOR
        XRT_MODULE_COMPOSITOR_CLIENT
        XRT_MODULE_COMPOSITOR_MULTI
        # Unused, but XRT_FEATURE_OPENXR requires the main or the null
        # compositor module.
        XRT_MODULE_COMPOSITOR_NULL
        XRT_MODULE_COMPOSITOR_UTIL
        XRT_MODULE_IPC
        XRT_MODULE_OPENXR_STATE_TRACKER
        XRT_FEATURE_OPENXR
        XRT_FEATURE_SERVICE
    # XRT_HAVE_SYSTEM_CJSON stays off. In the dev shell CMake finds the host's cJSON in /usr, which
    # the Nix loader does not find when the session starts.
    KEEP_SET
        OPENXR_FEATURES
)
set(GIT_DESC ${MONADO_REV})
# Steam's pressure-vessel shares only monado_comp_ipc and wivrn/comp_ipc into a game's container.
set(KESTREL_IPC_SOCKET monado_comp_ipc CACHE STRING "Socket relative to XDG_RUNTIME_DIR")
set(XRT_IPC_MSG_SOCK_FILENAME "${KESTREL_IPC_SOCKET}" CACHE STRING "" FORCE)
set(XRT_IPC_SERVICE_PID_FILENAME kestrel.pid CACHE STRING "" FORCE)
set(XRT_OXR_RUNTIME_SUFFIX kestrel CACHE STRING "" FORCE)
add_subdirectory(${monado_SOURCE_DIR} ${monado_BINARY_DIR} EXCLUDE_FROM_ALL SYSTEM)

corrosion_import_crate(
    MANIFEST_PATH ${CMAKE_CURRENT_SOURCE_DIR}/../../Cargo.toml
    CRATES kestrel-session
)
corrosion_add_cxxbridge(kestrel-session-bridge CRATE kestrel_session FILES lib.rs)
# The Rust core's audio sink links libpipewire dynamically, and a Rust
# static library does not carry its dynamic libraries.
find_package(PkgConfig REQUIRED)
pkg_check_modules(PIPEWIRE REQUIRED IMPORTED_TARGET libpipewire-0.3)

add_executable(
    kestrel-session
    main.cpp
    instance.cpp
    hmd.cpp
    controller.cpp
    tracker.cpp
    compositor.cpp
    squasher.cpp
)
target_compile_options(kestrel-session PRIVATE -Wall -Wextra -Werror)
target_link_libraries(
    kestrel-session
    PRIVATE
        kestrel-session-bridge
        PkgConfig::PIPEWIRE
        aux_math
        aux_os
        aux_render
        aux_shaders
        aux_util
        aux_vk
        base
        comp_multi
        comp_util
        ipc_server
        target_helpers
)
# The OpenXR runtime library and its manifest are what apps load, so build
# them together with the service.
add_dependencies(kestrel-session ${RUNTIME_TARGET})
