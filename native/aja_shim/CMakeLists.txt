cmake_minimum_required(VERSION 3.20)
project(aja_shim LANGUAGES NONE)

# Header contract only. The Rust workspace never runs CMake in Stage 0.
set(AJA_NTV2_SDK_DIR "$ENV{AJA_NTV2_SDK_DIR}" CACHE PATH "Local AJA libajantv2 (MIT) root")
add_library(aja_shim INTERFACE)
target_include_directories(aja_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}")
target_sources(aja_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}/aja_shim.h")
if(AJA_NTV2_SDK_DIR AND NOT IS_DIRECTORY "${AJA_NTV2_SDK_DIR}")
    message(FATAL_ERROR "AJA_NTV2_SDK_DIR does not point to a directory")
endif()
