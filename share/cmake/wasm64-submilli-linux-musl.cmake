# CMake toolchain file for wasm64-submilli-linux-musl (WasmOS ABI v2).
#
# Usage:
#   cmake -S . -B build \
#     -DCMAKE_TOOLCHAIN_FILE=<toolchain>/share/cmake/wasm64-submilli-linux-musl.cmake
#
# By default, WASMOS_TOOLCHAIN_DIR is inferred relative to this file
# (<toolchain>/share/cmake/wasm64-submilli-linux-musl.cmake) or read from
# the WASMOS_TOOLCHAIN_DIR environment variable.

set(CMAKE_SYSTEM_NAME Linux)
set(CMAKE_SYSTEM_PROCESSOR wasm64)

if(NOT DEFINED WASMOS_TOOLCHAIN_DIR)
    if(DEFINED ENV{WASMOS_TOOLCHAIN_DIR} AND NOT "$ENV{WASMOS_TOOLCHAIN_DIR}" STREQUAL "")
        set(WASMOS_TOOLCHAIN_DIR "$ENV{WASMOS_TOOLCHAIN_DIR}")
    else()
        get_filename_component(_wasmos_cmake_dir "${CMAKE_CURRENT_LIST_DIR}" REALPATH)
        get_filename_component(_wasmos_share_dir "${_wasmos_cmake_dir}" DIRECTORY)
        get_filename_component(WASMOS_TOOLCHAIN_DIR "${_wasmos_share_dir}" DIRECTORY)
    endif()
endif()

if(CMAKE_HOST_WIN32)
    set(_wasmos_exe ".exe")
else()
    set(_wasmos_exe "")
endif()

set(_wasmos_llvm_bin "${WASMOS_TOOLCHAIN_DIR}/llvm/bin")
set(_wasmos_sysroot "${WASMOS_TOOLCHAIN_DIR}/sysroot")

set(CMAKE_SYSROOT "${_wasmos_sysroot}")
set(CMAKE_C_COMPILER "${_wasmos_llvm_bin}/clang${_wasmos_exe}")
set(CMAKE_CXX_COMPILER "${_wasmos_llvm_bin}/clang++${_wasmos_exe}")
set(CMAKE_ASM_COMPILER "${_wasmos_llvm_bin}/clang${_wasmos_exe}")
set(CMAKE_C_COMPILER_TARGET "wasm64-submilli-linux-musl")
set(CMAKE_CXX_COMPILER_TARGET "wasm64-submilli-linux-musl")
set(CMAKE_ASM_COMPILER_TARGET "wasm64-submilli-linux-musl")

set(CMAKE_AR "${_wasmos_llvm_bin}/llvm-ar${_wasmos_exe}" CACHE FILEPATH "Archiver")
set(CMAKE_RANLIB "${_wasmos_llvm_bin}/llvm-ranlib${_wasmos_exe}" CACHE FILEPATH "Ranlib")
set(CMAKE_NM "${_wasmos_llvm_bin}/llvm-nm${_wasmos_exe}" CACHE FILEPATH "Nm")
set(CMAKE_OBJCOPY "${_wasmos_llvm_bin}/llvm-objcopy${_wasmos_exe}" CACHE FILEPATH "Objcopy")
set(CMAKE_OBJDUMP "${_wasmos_llvm_bin}/llvm-objdump${_wasmos_exe}" CACHE FILEPATH "Objdump")
set(CMAKE_STRIP "${_wasmos_llvm_bin}/llvm-strip${_wasmos_exe}" CACHE FILEPATH "Strip")

set(CMAKE_FIND_ROOT_PATH "${_wasmos_sysroot}")
set(CMAKE_FIND_ROOT_PATH_MODE_PROGRAM NEVER)
set(CMAKE_FIND_ROOT_PATH_MODE_LIBRARY ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_INCLUDE ONLY)
set(CMAKE_FIND_ROOT_PATH_MODE_PACKAGE ONLY)

# Wasm binaries do not carry ELF RPATHs; skipping RPATH prevents CMake from
# scheduling CMakeRelink.dir relinks that break `cmake --install` on non-ELF hosts.
set(CMAKE_SKIP_RPATH ON)
