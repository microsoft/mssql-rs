cmake_minimum_required(VERSION 3.15)
project(odbc_gtests LANGUAGES C CXX)

# C++17 is the minimum for GoogleTest (v1.15+).
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# threads (required by gtest on older glibc where pthread is separate)
find_package(Threads QUIET)
if(NOT Threads_FOUND)
    message(STATUS "FindThreads failed — falling back to -lpthread")
    set(CMAKE_THREAD_LIBS_INIT "-lpthread")
    set(THREADS_PREFER_PTHREAD_FLAG ON)
endif()

# ---------------------------------------------------------------------------
# Google Test via FetchContent
# ---------------------------------------------------------------------------
# msodbcsql uses a git submodule in third_party/googletest/.
# We use FetchContent for a self-contained build without submodule setup.
include(FetchContent)
FetchContent_Declare(
    googletest
    GIT_REPOSITORY https://github.com/google/googletest.git
    GIT_TAG 52eb8108c5bdec04579160ae17225d66034bd723 # v1.17.0
)
set(gtest_force_shared_crt ON CACHE BOOL "" FORCE)
FetchContent_MakeAvailable(googletest)

# ---------------------------------------------------------------------------
# Platform-specific ODBC libraries
# ---------------------------------------------------------------------------
if(WIN32)
    set(ODBC_LIBRARIES odbc32 odbccp32)
else()
    # On Linux / macOS, prefer unixODBC; fall back to iODBC on macOS.
    find_library(ODBC_LIB NAMES odbc odbc2 iodbc)
    if(NOT ODBC_LIB)
        message(FATAL_ERROR "Could not find an ODBC library (unixODBC or iODBC). "
                            "Install unixODBC-dev / libiodbc2-dev or equivalent.")
    endif()
    find_library(ODBCINST_LIB NAMES odbcinst iodbcinst)
    set(ODBC_LIBRARIES ${ODBC_LIB})
    if(ODBCINST_LIB)
        list(APPEND ODBC_LIBRARIES ${ODBCINST_LIB})
    endif()

    # Find ODBC headers (sql.h)
    find_path(ODBC_INCLUDE_DIR sql.h
        PATHS /opt/homebrew/include /usr/local/include /usr/include
    )
    if(NOT ODBC_INCLUDE_DIR)
        message(FATAL_ERROR "Could not find sql.h. "
                            "Ensure unixODBC headers are installed.")
    endif()
    message(STATUS "ODBC headers found at: ${ODBC_INCLUDE_DIR}")
endif()

# ---------------------------------------------------------------------------
# Unicode build mode (must come after googletest so the vendored gtest build
# is not compiled with UNICODE/_UNICODE).
# Windows defaults to ON because mssql-odbc exports wide (W) entrypoints. Unix
# stays narrow to exercise Driver Manager ANSI routing, including pre-connect
# attribute replay. Applies to odbc_test_lib and every test target below.
# ---------------------------------------------------------------------------
if(WIN32)
    set(_odbc_e2e_unicode_default ON)
else()
    set(_odbc_e2e_unicode_default OFF)
endif()
option(ODBC_E2E_FORCE_UNICODE "Build e2e tests with UNICODE/_UNICODE" ${_odbc_e2e_unicode_default})
if(ODBC_E2E_FORCE_UNICODE)
    add_compile_definitions(UNICODE _UNICODE)
    message(STATUS "ODBC e2e tests: UNICODE/_UNICODE enabled")
else()
    message(STATUS "ODBC e2e tests: UNICODE/_UNICODE disabled (platform default TCHAR mode)")
endif()

# ---------------------------------------------------------------------------
# odbc_test_lib  –  shared fixture + helpers (static library)
# ---------------------------------------------------------------------------
add_library(odbc_test_lib STATIC
    lib/odbc_test_fixture.cpp
    lib/odbc_test_utils.cpp
    lib/odbc_test_config.cpp
)
target_include_directories(odbc_test_lib PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}/include
)
if(ODBC_INCLUDE_DIR)
    target_include_directories(odbc_test_lib PUBLIC ${ODBC_INCLUDE_DIR})
endif()
target_link_libraries(odbc_test_lib PUBLIC
    gtest
    ${ODBC_LIBRARIES}
)
if(NOT WIN32)
    find_package(Iconv REQUIRED)
    target_link_libraries(odbc_test_lib PUBLIC Iconv::Iconv)
endif()
# odbc_concurrent_test.h runs test bodies on std::thread workers, and on Windows
# writes hang and crash minidumps through dbghelp.
if(TARGET Threads::Threads)
    target_link_libraries(odbc_test_lib PUBLIC Threads::Threads)
endif()
if(WIN32)
    target_link_libraries(odbc_test_lib PUBLIC dbghelp)
endif()
# Each ODBC_TEST_F instantiates every mode runner for its fixture, so a large
# converted file outgrows MSVC's default object section limit (C1128).
if(MSVC)
    target_compile_options(odbc_test_lib PUBLIC /bigobj)
endif()

# The ODBC_TEST_F concurrent variants (<name>_mt) are compiled only where they
# run: Windows by default. -DODBC_E2E_CONCURRENT=ON|OFF, or the same variable in
# the environment at configure time, overrides that (the Unix stress builds set
# the environment, which wins).
if(DEFINED ENV{ODBC_E2E_CONCURRENT})
    set(ODBC_E2E_CONCURRENT "$ENV{ODBC_E2E_CONCURRENT}")
elseif(NOT DEFINED ODBC_E2E_CONCURRENT)
    if(WIN32)
        set(ODBC_E2E_CONCURRENT ON)
    else()
        set(ODBC_E2E_CONCURRENT OFF)
    endif()
endif()
if(ODBC_E2E_CONCURRENT)
    message(STATUS "ODBC e2e tests: concurrent variants enabled")
else()
    target_compile_definitions(odbc_test_lib PUBLIC ODBC_E2E_SINGLE_THREADED)
    message(STATUS "ODBC e2e tests: concurrent variants disabled (ODBC_E2E_CONCURRENT=ON enables them)")
endif()

# ---------------------------------------------------------------------------
# include/odbc_sql_server_types.h copies values and layouts from msodbcsql.h
# rather than depending on it. Where msodbcsql.h is installed, compile a check
# that the two still agree; a mismatch fails the build. Nothing is linked or
# shipped. The header comes with the msodbcsql18 SDK feature on Windows (part of
# a default MSI install) and with the msodbcsql18 package on Linux.
# Override the search with -DMSODBCSQL_INCLUDE_DIR=<dir>.
# ---------------------------------------------------------------------------
set(_msodbcsql_hints)
if(WIN32)
    file(TO_CMAKE_PATH "$ENV{ProgramFiles}" _program_files)
    list(APPEND _msodbcsql_hints
         "${_program_files}/Microsoft SQL Server/Client SDK/ODBC/180/SDK/Include")
elseif(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    list(APPEND _msodbcsql_hints "/opt/microsoft/msodbcsql18/include")
endif()
find_path(MSODBCSQL_INCLUDE_DIR msodbcsql.h HINTS ${_msodbcsql_hints})
if(MSODBCSQL_INCLUDE_DIR)
    message(STATUS "Checking odbc_sql_server_types.h against ${MSODBCSQL_INCLUDE_DIR}/msodbcsql.h")
    add_library(msodbcsql_types_check OBJECT check/msodbcsql_types_check.cpp)
    target_include_directories(msodbcsql_types_check PRIVATE
        ${CMAKE_CURRENT_SOURCE_DIR}/include ${MSODBCSQL_INCLUDE_DIR})
    if(ODBC_INCLUDE_DIR)
        target_include_directories(msodbcsql_types_check PRIVATE ${ODBC_INCLUDE_DIR})
    endif()
else()
    message(STATUS "msodbcsql.h not found; skipping the odbc_sql_server_types.h check")
endif()

# ---------------------------------------------------------------------------
# Test registration
#
# An executable whose sources invoke ODBC_TEST_F or ODBC_TEST_F_MODES at the
# start of a line (odbc_concurrent_test.h) is registered twice when
# ODBC_E2E_CONCURRENT is on, so a concurrency failure cannot hide the
# single-threaded verdict in the parity report:
#   <name>     single-threaded tests only
#   <name>_mt  the concurrent variants only, labelled "mt" (ctest -L mt)
# Both filter on the mode suffixes rather than "*/*", because parameterized
# TEST_P names contain "/" too. A source converted after the last configure
# still runs every variant in <name> until CMake re-runs, so nothing is lost.
# On Unix <name>_mt runs through run_mt_test.sh, which can run it under gdb so
# a crash or watchdog abort prints every thread's stack (MSSQL_ODBC_MT_GDB=1).
# Such executables link lib/odbc_skip_aware_main.cpp: MSSQL_ODBC_MT_SKIP_MODES
# can skip every variant an entry selects, which must read as skipped (77), not
# as a pass.
# ---------------------------------------------------------------------------
set(ODBC_MT_MODE_FILTER "*/CrossThread:*/SharedEnv:*/SharedDbc:*/SharedStmt")

# Sets ${OUT_VAR} to ON when any of the sources uses ODBC_TEST_F(_MODES).
function(odbc_uses_concurrent_tests OUT_VAR)
    set(concurrent OFF)
    foreach(source IN LISTS ARGN)
        get_filename_component(path "${source}" ABSOLUTE BASE_DIR "${CMAKE_CURRENT_SOURCE_DIR}")
        if(EXISTS "${path}")
            file(STRINGS "${path}" invocations REGEX "^ODBC_TEST_F(_MODES)?\\(")
            if(invocations)
                set(concurrent ON)
            endif()
        endif()
    endforeach()
    set(${OUT_VAR} ${concurrent} PARENT_SCOPE)
endfunction()

function(odbc_register_ctest TEST_NAME)
    odbc_uses_concurrent_tests(concurrent ${ARGN})
    if(concurrent AND ODBC_E2E_CONCURRENT)
        add_test(NAME ${TEST_NAME} COMMAND ${TEST_NAME} "--gtest_filter=-${ODBC_MT_MODE_FILTER}")
        if(UNIX)
            add_test(NAME ${TEST_NAME}_mt
                     COMMAND sh "${CMAKE_CURRENT_SOURCE_DIR}/run_mt_test.sh"
                             $<TARGET_FILE:${TEST_NAME}> "--gtest_filter=${ODBC_MT_MODE_FILTER}")
        else()
            add_test(NAME ${TEST_NAME}_mt
                     COMMAND ${TEST_NAME} "--gtest_filter=${ODBC_MT_MODE_FILTER}")
        endif()
        # The two entries share fixture naming and must not run together.
        set_tests_properties(${TEST_NAME}_mt PROPERTIES
            SKIP_RETURN_CODE 77 LABELS mt RESOURCE_LOCK ${TEST_NAME})
    else()
        add_test(NAME ${TEST_NAME} COMMAND ${TEST_NAME})
    endif()
    set_tests_properties(${TEST_NAME} PROPERTIES
        SKIP_RETURN_CODE 77 RESOURCE_LOCK ${TEST_NAME})
endfunction()

# ---------------------------------------------------------------------------
# Helper function: add a test executable under tests/
# Usage:  add_odbc_test(smoke_test tests/smoke_test.cpp)
# ---------------------------------------------------------------------------
function(add_odbc_test TEST_NAME)
    odbc_uses_concurrent_tests(concurrent ${ARGN})
    if(concurrent)
        add_executable(${TEST_NAME} ${ARGN} lib/odbc_skip_aware_main.cpp)
        target_link_libraries(${TEST_NAME} PRIVATE odbc_test_lib)
    else()
        add_executable(${TEST_NAME} ${ARGN})
        target_link_libraries(${TEST_NAME} PRIVATE odbc_test_lib gtest_main)
    endif()
    odbc_register_ctest(${TEST_NAME} ${ARGN})
endfunction()

# ---------------------------------------------------------------------------
# Helper function: a test that loads the driver directly by path and so skips
# wholesale on a leg where MSSQL_ODBC_DLL is not set.
#
# Links lib/odbc_skip_aware_main.cpp instead of gtest_main so a fully-skipped
# run exits 77; see that file for why ctest needs the distinct exit code.
# ---------------------------------------------------------------------------
function(add_odbc_direct_load_test TEST_NAME)
    add_executable(${TEST_NAME} ${ARGN} lib/odbc_skip_aware_main.cpp)
    target_link_libraries(${TEST_NAME} PRIVATE odbc_test_lib)
    odbc_register_ctest(${TEST_NAME} ${ARGN})
endfunction()

# ---------------------------------------------------------------------------
# Helper function: a multithreaded-only test (tests/multithreaded_tests/) that
# reads the MSSQL_ODBC_MT_* settings itself rather than through ODBC_TEST_F.
# It has no single-threaded form, so it registers only <name>_mt, labelled "mt"
# and "mt_weekly": only the weekly profile runs it (PR excludes mt_weekly).
# It is built only with ODBC_E2E_CONCURRENT. The explicit --gtest_filter keeps an
# inherited GTEST_FILTER from selecting none of its tests, which would pass.
# Usage:  add_odbc_mt_only_test(name sources...)
# ---------------------------------------------------------------------------
function(add_odbc_mt_only_test TEST_NAME)
    if(NOT ODBC_E2E_CONCURRENT)
        return()
    endif()
    add_executable(${TEST_NAME} ${ARGN} lib/odbc_skip_aware_main.cpp)
    target_link_libraries(${TEST_NAME} PRIVATE odbc_test_lib)
    if(UNIX)
        add_test(NAME ${TEST_NAME}_mt
                 COMMAND sh "${CMAKE_CURRENT_SOURCE_DIR}/run_mt_test.sh" $<TARGET_FILE:${TEST_NAME}>
                         "--gtest_filter=*")
    else()
        add_test(NAME ${TEST_NAME}_mt COMMAND ${TEST_NAME} "--gtest_filter=*")
    endif()
    set_tests_properties(${TEST_NAME}_mt PROPERTIES SKIP_RETURN_CODE 77 LABELS "mt;mt_weekly")
endfunction()

# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------
enable_testing()

add_odbc_test(odbc_diagnostics_mutex_test tests/odbc_diagnostics_mutex_test.cpp)
set_tests_properties(odbc_diagnostics_mutex_test PROPERTIES TIMEOUT 30)

add_odbc_test(smoke_test         tests/smoke_test.cpp)
add_odbc_test(json_parameter_test tests/json_parameter_test.cpp)
add_odbc_test(alloc_env_test     tests/alloc_env_test.cpp)
add_odbc_test(alloc_dbc_test     tests/alloc_dbc_test.cpp)
add_odbc_test(alloc_stmt_test    tests/alloc_stmt_test.cpp)
add_odbc_test(free_handle_test   tests/free_handle_test.cpp)
add_odbc_test(set_env_attr_test  tests/set_env_attr_test.cpp)
add_odbc_test(get_diag_rec_test  tests/get_diag_rec_test.cpp)
add_odbc_test(describe_col_test  tests/describe_col_test.cpp)
add_odbc_test(col_attribute_test tests/col_attribute_test.cpp)
add_odbc_test(json_result_test tests/json_result_test.cpp)
# Alias-type name lookups can deadlock with other suites' schema changes.
foreach(entry col_attribute_test col_attribute_test_mt)
    if(TEST ${entry})
        set_tests_properties(${entry} PROPERTIES RUN_SERIAL TRUE)
    endif()
endforeach()
add_odbc_test(fetch_scroll_test tests/fetch_scroll_test.cpp)
add_odbc_test(numeric_text_truncation_test tests/numeric_text_truncation_test.cpp)
if(CMAKE_SYSTEM_NAME STREQUAL "Linux")
    add_executable(get_data_iso88591_test
        tests/get_data_iso88591_test.cpp
        lib/odbc_iso88591_main.cpp
    )
    target_link_libraries(get_data_iso88591_test PRIVATE odbc_test_lib)
    odbc_register_ctest(get_data_iso88591_test tests/get_data_iso88591_test.cpp)
endif()
add_odbc_test(num_result_cols_test tests/num_result_cols_test.cpp)
add_odbc_test(get_diag_field_test tests/get_diag_field_test.cpp)
add_odbc_test(get_desc_field_test tests/get_desc_field_test.cpp)
add_odbc_test(data_classification_test tests/data_classification_test.cpp)
add_odbc_test(set_desc_field_test tests/set_desc_field_test.cpp)
add_odbc_test(get_desc_rec_test tests/get_desc_rec_test.cpp)
add_odbc_test(set_desc_rec_test tests/set_desc_rec_test.cpp)
add_odbc_test(alloc_free_desc_test tests/alloc_free_desc_test.cpp)
add_odbc_test(driver_connect_test tests/driver_connect_test.cpp)
if(UNIX)
    option(ODBC_E2E_RELEASE_DRIVER "Use release-driver stack budgets" OFF)
    add_odbc_test(small_stack_connect_test tests/multithreaded_tests/small_stack_connect_test.cpp)
    if(ODBC_E2E_RELEASE_DRIVER)
        target_compile_definitions(small_stack_connect_test PRIVATE ODBC_E2E_RELEASE_DRIVER)
    endif()
    set_tests_properties(small_stack_connect_test PROPERTIES TIMEOUT 60)
endif()
add_odbc_test(exec_direct_test   tests/exec_direct_test.cpp)
add_odbc_test(statement_text_length_test tests/statement_text_length_test.cpp)
add_odbc_test(cancel_test        tests/multithreaded_tests/cancel_test.cpp)
if(WIN32)
    target_link_libraries(cancel_test PRIVATE ws2_32)
endif()
# This executable runs all cancellation scenarios under one CTest timeout.
set_tests_properties(cancel_test PROPERTIES TIMEOUT 90)
add_odbc_test(shared_connection_busy_test tests/multithreaded_tests/shared_connection_busy_test.cpp)
add_odbc_test(concurrent_harness_test tests/multithreaded_tests/concurrent_harness_test.cpp)
add_odbc_mt_only_test(handle_lifecycle_test tests/multithreaded_tests/handle_lifecycle_test.cpp)
add_odbc_mt_only_test(fault_recovery_test tests/multithreaded_tests/fault_recovery_test.cpp)
if(WIN32)
    foreach(mt_socket_test handle_lifecycle_test fault_recovery_test)
        if(TARGET ${mt_socket_test})
            target_link_libraries(${mt_socket_test} PRIVATE ws2_32)
        endif()
    endforeach()
endif()
add_odbc_test(more_results_test  tests/more_results_test.cpp)
add_odbc_test(output_params_test tests/output_params_test.cpp)
add_odbc_test(dml_output_test    tests/dml_output_test.cpp)
add_odbc_test(call_routing_test tests/call_routing_test.cpp)
add_odbc_test(execute_test       tests/execute_test.cpp)
add_odbc_test(param_char_conversions_test tests/param_char_conversions_test.cpp)
add_odbc_test(param_conversions_test tests/param_conversions_test.cpp)
add_odbc_test(param_binary_conversions_test tests/param_binary_conversions_test.cpp)
add_odbc_test(long_params_test tests/long_params_test.cpp)
add_odbc_test(many_params_test tests/many_params_test.cpp)
add_odbc_test(describe_param_test tests/describe_param_test.cpp)
add_odbc_test(tvp_test tests/tvp_test.cpp)
add_odbc_test(json_tvp_test tests/json_tvp_test.cpp)
add_odbc_test(escape_sequence_test tests/escape_sequence_test.cpp)
add_odbc_test(api_contract_test tests/api_contract_test.cpp)
add_odbc_test(get_data_test      tests/get_data_test.cpp)
# A reference driver without VectorTypeSupport skips every case; the skip-aware
# main reports that as 77 instead of a pass.
add_executable(vector_test tests/vector_test.cpp lib/odbc_skip_aware_main.cpp)
target_link_libraries(vector_test PRIVATE odbc_test_lib)
odbc_register_ctest(vector_test tests/vector_test.cpp)
add_executable(client_code_page_test
    tests/client_code_page_test.cpp
    lib/odbc_skip_aware_main.cpp
)
target_link_libraries(client_code_page_test PRIVATE odbc_test_lib)
foreach(code_page IN ITEMS
        437 850 874 932 936 949 950 1250 1251 1252 1253 1254 1255 1256 1257 1258 65001)
    set(test_name client_code_page_${code_page})
    if(ODBC_E2E_CONCURRENT)
        add_test(NAME ${test_name}
                 COMMAND client_code_page_test "--gtest_filter=-${ODBC_MT_MODE_FILTER}")
        if(UNIX)
            add_test(NAME ${test_name}_mt
                     COMMAND sh "${CMAKE_CURRENT_SOURCE_DIR}/run_mt_test.sh"
                             $<TARGET_FILE:client_code_page_test>
                             "--gtest_filter=${ODBC_MT_MODE_FILTER}")
        else()
            add_test(NAME ${test_name}_mt
                     COMMAND client_code_page_test "--gtest_filter=${ODBC_MT_MODE_FILTER}")
        endif()
        set_tests_properties(${test_name}_mt PROPERTIES SKIP_RETURN_CODE 77 LABELS mt)
        set_tests_properties(${test_name}_mt PROPERTIES
                             ENVIRONMENT "MSSQL_ODBC_TEST_CLIENT_CODE_PAGE=${code_page}")
    else()
        add_test(NAME ${test_name} COMMAND client_code_page_test)
    endif()
    set_tests_properties(${test_name} PROPERTIES
                         SKIP_RETURN_CODE 77
                         ENVIRONMENT "MSSQL_ODBC_TEST_CLIENT_CODE_PAGE=${code_page}")
endforeach()
add_odbc_test(binary_fetch_test tests/binary_fetch_test.cpp)
add_odbc_test(bin_to_char_test tests/bin_to_char_test.cpp)
add_odbc_test(get_type_info_test tests/get_type_info_test.cpp)
add_odbc_test(get_info_test      tests/get_info_test.cpp)
add_odbc_test(catalog_test       tests/catalog_test.cpp)
add_odbc_test(json_catalog_test  tests/json_catalog_test.cpp)
add_odbc_test(row_count_test     tests/row_count_test.cpp)
add_odbc_test(transaction_test   tests/transaction_test.cpp)
add_odbc_test(session_recovery_test tests/session_recovery_test.cpp)
if(WIN32)
    target_link_libraries(session_recovery_test PRIVATE ws2_32)
endif()
add_odbc_test(connection_pool_test tests/connection_pool_test.cpp)
add_odbc_test(attributes_test    tests/attributes_test.cpp)
add_odbc_test(param_array_test   tests/param_array_test.cpp)
add_odbc_test(connection_busy_test tests/connection_busy_test.cpp)
add_odbc_test(datetime_types_test tests/datetime_types_test.cpp)
add_odbc_test(time_to_timestamp_test tests/time_to_timestamp_test.cpp)
add_odbc_test(numeric_types_test  tests/numeric_types_test.cpp)
add_odbc_test(text_money_types_test tests/text_money_types_test.cpp)
add_odbc_test(fetch_error_semantics_test tests/fetch_error_semantics_test.cpp)
add_odbc_test(prepared_metadata_refresh_test tests/prepared_metadata_refresh_test.cpp)
add_odbc_direct_load_test(dll_unload_stress_test tests/dll_unload_stress_test.cpp)
add_odbc_direct_load_test(trace_rotation_test tests/trace_rotation_test.cpp)

# Fresh CI agents have no CTest cost history; start the longest entries first
# so they do not form the tail of a parallel run.
foreach(entry_cost get_data_test_mt:75 param_conversions_test_mt:75
                   execute_test_mt:45 fetch_scroll_test_mt:42 param_array_test_mt:30)
    string(REPLACE ":" ";" entry_cost "${entry_cost}")
    list(GET entry_cost 0 entry)
    list(GET entry_cost 1 cost)
    if(TEST ${entry})
        set_tests_properties(${entry} PROPERTIES COST ${cost})
    endif()
endforeach()
