cmake_minimum_required(VERSION 3.20)
project(decklink_shim LANGUAGES NONE)

# Interface target for consumers of the C header. Cargo uses build.rs
# for the actual adapter, including Windows MIDL or Linux dispatch.
set(DECKLINK_SDK_DIR "$ENV{DECKLINK_SDK_DIR}" CACHE PATH "Local Blackmagic Desktop Video SDK root")
add_library(decklink_shim INTERFACE)
target_include_directories(decklink_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}")
target_sources(decklink_shim INTERFACE "${CMAKE_CURRENT_SOURCE_DIR}/decklink_shim.h"
                                        "${CMAKE_CURRENT_SOURCE_DIR}/../skmix_sdi.h")
if(DECKLINK_SDK_DIR AND NOT IS_DIRECTORY "${DECKLINK_SDK_DIR}")
    message(FATAL_ERROR "DECKLINK_SDK_DIR does not point to a directory")
endif()
