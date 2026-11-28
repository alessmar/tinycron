cmake_minimum_required(VERSION 3.10)
project(tinycron C)

# Point these at a built lwan source tree (the Dockerfile does this).
set(LWAN_SRC "" CACHE PATH "lwan source directory")
set(LWAN_BUILD "" CACHE PATH "lwan build directory")

find_package(PkgConfig REQUIRED)
pkg_check_modules(SQLITE REQUIRED sqlite3)
pkg_check_modules(CURL REQUIRED libcurl)
pkg_check_modules(SSL REQUIRED openssl)

set(CMAKE_C_STANDARD 11)
add_compile_options(-Wall -Wextra -O2)

enable_testing()
add_executable(test_cron tests/test_cron.c src/cron.c)
target_include_directories(test_cron PRIVATE src)
add_test(NAME cron COMMAND test_cron)

add_executable(tinycron src/main.c src/cron.c)
target_include_directories(tinycron PRIVATE src)
target_include_directories(tinycron PRIVATE ${LWAN_SRC}/src/lib ${LWAN_BUILD})
target_compile_options(tinycron PRIVATE -include ${LWAN_BUILD}/lwan-build-config.h)
# NDEBUG must match the lwan Release build
target_compile_definitions(tinycron PRIVATE NDEBUG INDEX_HTML_PATH="${CMAKE_CURRENT_SOURCE_DIR}/web/index.html")
target_link_libraries(tinycron
    -Wl,--whole-archive ${LWAN_BUILD}/src/lib/liblwan.a -Wl,--no-whole-archive
    ${SQLITE_LIBRARIES} -ldeflate -lbrotlienc -lbrotlidec -lbrotlicommon -lz -lm -lpthread -ldl)

# Any other tests/test_*.c is built against plugins/ (a test may #include a plugin source to reach its static
# helpers) and run too.
file(GLOB extra_tests ${CMAKE_CURRENT_SOURCE_DIR}/tests/test_*.c)
list(REMOVE_ITEM extra_tests ${CMAKE_CURRENT_SOURCE_DIR}/tests/test_cron.c)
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
