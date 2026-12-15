cmake_minimum_required(VERSION 3.20)
project(decklink_shim LANGUAGES NONE)

# Header contract only. The Rust workspace never runs CMake in Stage 0.
set(DECKLINK_SDK_DIR "$ENV{DECKLINK_SDK_DIR}" CACHE PATH "Local Blackmagic Desktop Video SDK root")
add_library(decklink_shim INTERFACE)
target_include_directories(decklink_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}")
target_sources(decklink_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}/decklink_shim.h")
if(DECKLINK_SDK_DIR AND NOT IS_DIRECTORY "${DECKLINK_SDK_DIR}")
    message(FATAL_ERROR "DECKLINK_SDK_DIR does not point to a directory")
endif()
