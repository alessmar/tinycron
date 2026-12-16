cmake_minimum_required(VERSION 3.10)
project(tinycron C)

# The server is Rust (cargo, see Cargo.toml). CMake builds the C plugins in plugins/ and their tests.

find_package(PkgConfig REQUIRED)
pkg_check_modules(CURL REQUIRED libcurl)
pkg_check_modules(SSL REQUIRED openssl)

set(CMAKE_C_STANDARD 11)
add_compile_options(-Wall -Wextra -O2)

enable_testing()

# Every tests/test_*.c is built against plugins/ (a test may #include a plugin source to reach its static
# helpers) and run too.
file(GLOB extra_tests ${CMAKE_CURRENT_SOURCE_DIR}/tests/test_*.c)
foreach(src ${extra_tests})
    get_filename_component(tname ${src} NAME_WE)
    add_executable(${tname} ${src})
    target_include_directories(${tname} PRIVATE plugins ${CURL_INCLUDE_DIRS} ${SSL_INCLUDE_DIRS})
    target_link_libraries(${tname} ${CURL_LIBRARIES} ${SSL_LIBRARIES} -lm)
    add_test(NAME ${tname} COMMAND ${tname})
endforeach()

# Plugins: sources in plugins/, built as modules into <build>/plugins/. Each exports `int tc_<job>(int argc, char **argv)`
# functions that a task runs as "@name" (tc_main) or "@name:job". Only the short-lived child of a run loads them,
# so the server does not map libcurl/OpenSSL.
function(tinycron_plugin name)
    add_library(${name} MODULE ${ARGN})
    set_target_properties(${name} PROPERTIES PREFIX "" LIBRARY_OUTPUT_DIRECTORY ${CMAKE_BINARY_DIR}/plugins)
    target_include_directories(${name} PRIVATE ${CURL_INCLUDE_DIRS} ${SSL_INCLUDE_DIRS})
    target_link_libraries(${name} ${CURL_LIBRARIES} ${SSL_LIBRARIES} -lm)
endfunction()

# Every plugins/*.c becomes plugins/<name>.so: drop a source file in and it is built.
file(GLOB plugin_sources ${CMAKE_CURRENT_SOURCE_DIR}/plugins/*.c)
foreach(src ${plugin_sources})
    get_filename_component(pname ${src} NAME_WE)
    tinycron_plugin(${pname} ${src})
endforeach()
